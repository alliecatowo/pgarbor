using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.IO;
using System.Text;
using System.Text.Json;
using System.Threading;
using System.Threading.Tasks;

namespace PGArbor;

/// <summary>
/// Exception thrown when a PGArbor CLI invocation fails.
/// </summary>
public sealed class PGArborException : Exception
{
    public int ExitCode { get; }
    public string Stdout { get; }
    public string Stderr { get; }
    public string? SqlState { get; }

    public PGArborException(string message, int exitCode = -1, string stdout = "", string stderr = "", string? sqlState = null)
        : base(message)
    {
        ExitCode = exitCode;
        Stdout = stdout;
        Stderr = stderr;
        SqlState = sqlState;
    }
}

/// <summary>
/// Zero-dependency starter .NET SDK wrapping the local <c>pgarbor --json</c> CLI
/// and providing Wave 30 branch-routing URL helpers for Npgsql/libpq clients.
/// </summary>
public sealed class PGArborClient
{
    private static long _ephemeralSeq;

    public string FilePath { get; }
    public string Branch { get; }
    public string Binary { get; }

    public PGArborClient(string filePath, string branch = "main", string binary = "pgarbor")
    {
        if (string.IsNullOrWhiteSpace(filePath))
        {
            throw new ArgumentException("filePath must not be empty.", nameof(filePath));
        }
        ValidateBranchName(branch);
        FilePath = filePath;
        Branch = branch;
        Binary = string.IsNullOrWhiteSpace(binary) ? "pgarbor" : binary;
    }

    public Task<JsonDocument> InitAsync(CancellationToken ct = default) =>
        RunJsonAsync(new[] { "init", CliPath() }, null, ct);

    public async Task<PGArborClient> ForkAsync(string name, CancellationToken ct = default)
    {
        ValidateBranchName(name);
        await RunCliAsync(new[] { "branch", "create", name, $"--from={Branch}", "--db", CliPath() }, null, ct)
            .ConfigureAwait(false);
        return new PGArborClient(FilePath, name, Binary);
    }

    public Task<JsonDocument> ListBranchesAsync(CancellationToken ct = default) =>
        RunJsonAsync(new[] { "branch", "list", "--db", CliPath() }, null, ct);

    public Task DeleteBranchAsync(string name, CancellationToken ct = default)
    {
        ValidateBranchName(name);
        return RunCliAsync(new[] { "branch", "delete", name, "--yes", "--db", CliPath() }, null, ct);
    }

    public Task<JsonDocument> DiffAsync(string name, string? against = null, CancellationToken ct = default)
    {
        ValidateBranchName(name);
        var args = new List<string> { "branch", "diff", name, "--db", CliPath() };
        if (!string.IsNullOrEmpty(against))
        {
            ValidateBranchName(against);
            args.Add($"--against={against}");
        }
        return RunJsonAsync(args, null, ct);
    }

    public Task ResetBranchAsync(string name, string target, CancellationToken ct = default)
    {
        ValidateBranchName(name);
        ValidateBranchName(target);
        return RunCliAsync(new[] { "branch", "reset", name, $"--to-branch={target}", "--yes", "--db", CliPath() }, null, ct);
    }

    public Task<JsonDocument> QueryAsync(string sql, CancellationToken ct = default)
    {
        ArgumentNullException.ThrowIfNull(sql);
        return RunJsonAsync(new[] { "exec", CliPath(), $"--branch={Branch}", "--command-stdin" }, sql, ct);
    }

    public Task<JsonDocument> StatusAsync(CancellationToken ct = default) =>
        RunJsonAsync(new[] { "status", CliPath() }, null, ct);

    public Task<JsonDocument> DoctorAsync(CancellationToken ct = default) =>
        RunJsonAsync(new[] { "doctor", CliPath() }, null, ct);

    /// <summary>
    /// Creates a unique ephemeral copy-on-write branch, invokes <paramref name="action"/>,
    /// and always deletes the branch afterwards.
    /// </summary>
    public async Task<T> WithEphemeralBranchAsync<T>(
        Func<PGArborClient, Task<T>> action,
        string prefix = "ephemeral",
        CancellationToken ct = default)
    {
        ArgumentNullException.ThrowIfNull(action);
        ValidateBranchName(prefix);
        var seq = Interlocked.Increment(ref _ephemeralSeq);
        var name = $"{prefix}-{Environment.ProcessId}-{seq}";
        var scratch = await ForkAsync(name, ct).ConfigureAwait(false);
        Exception? primaryException = null;
        try
        {
            return await action(scratch).ConfigureAwait(false);
        }
        catch (Exception ex)
        {
            primaryException = ex;
            throw;
        }
        finally
        {
            try
            {
                await DeleteBranchAsync(name, CancellationToken.None).ConfigureAwait(false);
            }
            catch when (primaryException is not null)
            {
                // Preserve the original user exception thrown by action.
            }
        }
    }

    /// <summary>
    /// Rewrites a PostgreSQL URL to route to <paramref name="branch"/> via <c>database%40branch</c>.
    /// </summary>
    public static string BranchUrl(string baseUrl, string branch)
    {
        if (string.IsNullOrWhiteSpace(baseUrl))
        {
            throw new ArgumentException("baseUrl must not be empty.", nameof(baseUrl));
        }
        ValidateBranchName(branch);

        var hashIdx = baseUrl.IndexOf('#');
        var withoutHash = hashIdx >= 0 ? baseUrl[..hashIdx] : baseUrl;
        var hash = hashIdx >= 0 ? baseUrl[hashIdx..] : string.Empty;

        var queryIdx = withoutHash.IndexOf('?');
        var withoutQuery = queryIdx >= 0 ? withoutHash[..queryIdx] : withoutHash;
        var query = queryIdx >= 0 ? withoutHash[queryIdx..] : string.Empty;

        var schemeIdx = withoutQuery.IndexOf("://", StringComparison.Ordinal);
        if (schemeIdx < 0)
        {
            throw new ArgumentException("Invalid PostgreSQL URL: missing scheme separator '://'.", nameof(baseUrl));
        }
        var rest = withoutQuery[(schemeIdx + 3)..];
        var slashIdx = rest.IndexOf('/');
        var authority = slashIdx >= 0 ? withoutQuery[..(schemeIdx + 3 + slashIdx)] : withoutQuery;
        var rawDb = slashIdx >= 0 ? rest[(slashIdx + 1)..] : string.Empty;

        var decodedDb = string.IsNullOrEmpty(rawDb) ? "postgres" : Uri.UnescapeDataString(rawDb);
        var atIdx = decodedDb.LastIndexOf('@');
        var baseDb = atIdx >= 0 ? decodedDb[..atIdx] : decodedDb;
        if (string.IsNullOrEmpty(baseDb))
        {
            baseDb = "postgres";
        }

        return $"{authority}/{Uri.EscapeDataString(baseDb)}%40{Uri.EscapeDataString(branch)}{query}{hash}";
    }

    private string CliPath() =>
        Path.IsPathFullyQualified(FilePath) ? FilePath : $".{Path.DirectorySeparatorChar}{FilePath}";

    private static void ValidateBranchName(string name)
    {
        if (string.IsNullOrEmpty(name) || name.StartsWith('-'))
        {
            throw new ArgumentException($"Invalid branch name: {name}", nameof(name));
        }
        foreach (var ch in name)
        {
            if (ch < 0x20 || ch == 0x7f)
            {
                throw new ArgumentException("Branch name contains control characters.", nameof(name));
            }
        }
    }

    private async Task<string> RunCliAsync(IEnumerable<string> args, string? stdin, CancellationToken ct)
    {
        var psi = new ProcessStartInfo(Binary)
        {
            RedirectStandardInput = true,
            RedirectStandardOutput = true,
            RedirectStandardError = true,
            UseShellExecute = false,
            StandardOutputEncoding = Encoding.UTF8,
            StandardErrorEncoding = Encoding.UTF8,
        };
        psi.ArgumentList.Add("--json");
        foreach (var arg in args)
        {
            psi.ArgumentList.Add(arg);
        }

        using var proc = Process.Start(psi) ?? throw new PGArborException("Failed to start pgarbor CLI.");
        Task<string>? stdoutTask = null;
        Task<string>? stderrTask = null;
        try
        {
            stdoutTask = proc.StandardOutput.ReadToEndAsync(ct);
            stderrTask = proc.StandardError.ReadToEndAsync(ct);
            Exception? stdinError = null;
            try
            {
                if (!string.IsNullOrEmpty(stdin))
                {
                    await proc.StandardInput.WriteAsync(stdin.AsMemory(), ct).ConfigureAwait(false);
                    await proc.StandardInput.FlushAsync(ct).ConfigureAwait(false);
                }
                proc.StandardInput.Close();
            }
            catch (IOException ex)
            {
                stdinError = ex;
                try { proc.StandardInput.Close(); } catch (IOException) { }
            }

            await proc.WaitForExitAsync(ct).ConfigureAwait(false);
            var stdout = await stdoutTask.ConfigureAwait(false);
            var stderr = await stderrTask.ConfigureAwait(false);

            if (proc.ExitCode != 0)
            {
                var msg = string.IsNullOrWhiteSpace(stderr) ? stdout.Trim() : stderr.Trim();
                string? sqlState = null;
                try
                {
                    using var doc = JsonDocument.Parse(msg);
                    var root = doc.RootElement;
                    if (root.TryGetProperty("error", out var errProp) && errProp.ValueKind == JsonValueKind.Object)
                    {
                        root = errProp;
                    }
                    if (root.TryGetProperty("sqlstate", out var st))
                    {
                        sqlState = st.GetString();
                    }
                    if (root.TryGetProperty("message", out var mp) && mp.GetString() is { } parsedMsg)
                    {
                        msg = parsedMsg;
                    }
                }
                catch (JsonException)
                {
                    // Keep raw stderr/stdout message.
                }
                throw new PGArborException(msg, proc.ExitCode, stdout, stderr, sqlState);
            }
            if (stdinError is not null)
            {
                throw new PGArborException(
                    $"Failed to write stdin to pgarbor CLI: {stdinError.Message}",
                    proc.ExitCode,
                    stdout,
                    stderr);
            }
            return stdout;
        }
        finally
        {
            // Observe stdout/stderr tasks before Kill so faults do not go unobserved even if Kill throws.
            _ = stdoutTask?.ContinueWith(
                static t => _ = t.Exception,
                CancellationToken.None,
                TaskContinuationOptions.OnlyOnFaulted | TaskContinuationOptions.ExecuteSynchronously,
                TaskScheduler.Default);
            _ = stderrTask?.ContinueWith(
                static t => _ = t.Exception,
                CancellationToken.None,
                TaskContinuationOptions.OnlyOnFaulted | TaskContinuationOptions.ExecuteSynchronously,
                TaskScheduler.Default);
            try
            {
                if (!proc.HasExited)
                {
                    proc.Kill(entireProcessTree: true);
                }
            }
            catch (InvalidOperationException)
            {
                // Process exited between HasExited check and Kill.
            }
            catch (System.ComponentModel.Win32Exception)
            {
                // Best-effort cleanup when terminating the process tree fails or is denied.
            }
            catch (AggregateException)
            {
                // Best-effort cleanup when terminating the process tree aggregates errors.
            }
        }
    }

    private async Task<JsonDocument> RunJsonAsync(IEnumerable<string> args, string? stdin, CancellationToken ct)
    {
        var raw = await RunCliAsync(args, stdin, ct).ConfigureAwait(false);
        return string.IsNullOrWhiteSpace(raw) ? JsonDocument.Parse("{}") : JsonDocument.Parse(raw);
    }
}

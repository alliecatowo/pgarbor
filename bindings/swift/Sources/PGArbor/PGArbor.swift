import Foundation

/// Error thrown by ``PGArborClient`` operations.
public struct PGArborError: Error, LocalizedError, Sendable {
    public let message: String
    public let exitCode: Int32
    public let stdout: String
    public let stderr: String
    public let sqlState: String?

    public var errorDescription: String? {
        if let code = sqlState, !code.isEmpty {
            return "\(code): \(message)"
        }
        return message
    }
}

/// Zero-dependency starter Swift SDK wrapping the local `pgarbor --json` CLI
/// and providing Wave 30 branch-routing URL helpers (`database%40branch`).
public final class PGArborClient: @unchecked Sendable {
    private static let seqLock = NSLock()
    private static var ephemeralSeq: UInt64 = 0

    public let file: String
    public let branch: String
    public let binary: String

    public init(file: String, branch: String = "main", binary: String = "pgarbor") throws {
        guard !file.isEmpty else {
            throw PGArborError(message: "file must not be empty", exitCode: -1, stdout: "", stderr: "", sqlState: nil)
        }
        try Self.validateBranchName(branch)
        self.file = file
        self.branch = branch
        self.binary = binary.isEmpty ? "pgarbor" : binary
    }

    public func initDatabase() throws -> [String: Any] {
        return try runJSON(["init", cliPath()])
    }

    public func fork(_ name: String) throws -> PGArborClient {
        try Self.validateBranchName(name)
        _ = try runCLI(["branch", "create", name, "--from=\(branch)", "--db", cliPath()])
        return try PGArborClient(file: file, branch: name, binary: binary)
    }

    public func branches() throws -> [[String: Any]] {
        let report = try runJSON(["branch", "list", "--db", cliPath()])
        return report["branches"] as? [[String: Any]] ?? []
    }

    public func deleteBranch(_ name: String) throws {
        try Self.validateBranchName(name)
        _ = try runCLI(["branch", "delete", name, "--yes", "--db", cliPath()])
    }

    public func diff(_ name: String, against: String? = nil) throws -> [String: Any] {
        try Self.validateBranchName(name)
        var args = ["branch", "diff", name, "--db", cliPath()]
        if let against = against, !against.isEmpty {
            try Self.validateBranchName(against)
            args.append("--against=\(against)")
        }
        return try runJSON(args)
    }

    public func resetBranch(_ name: String, to target: String) throws {
        try Self.validateBranchName(name)
        try Self.validateBranchName(target)
        _ = try runCLI(["branch", "reset", name, "--to-branch=\(target)", "--yes", "--db", cliPath()])
    }

    public func query(_ sql: String) throws -> [String: Any] {
        return try runJSON(["exec", cliPath(), "--branch=\(branch)", "--command-stdin"], stdin: sql)
    }

    public func status() throws -> [String: Any] {
        return try runJSON(["status", cliPath()])
    }

    public func doctor() throws -> [String: Any] {
        return try runJSON(["doctor", cliPath()])
    }

    /// Creates a unique ephemeral branch, executes `body`, and always deletes the branch afterwards.
    public func withEphemeralBranch<T>(prefix: String = "ephemeral", _ body: (PGArborClient) throws -> T) throws -> T {
        try Self.validateBranchName(prefix)
        let seq = Self.nextSeq()
        let name = "\(prefix)-\(ProcessInfo.processInfo.processIdentifier)-\(seq)"
        let scratch = try fork(name)
        let result: T
        do {
            result = try body(scratch)
        } catch {
            try? deleteBranch(name)
            throw error
        }
        try deleteBranch(name)
        return result
    }

    /// Rewrites a PostgreSQL URL to route to `branch` using Wave 30 `database%40branch` syntax.
    public static func branchURL(_ baseURL: String, branch: String) throws -> String {
        guard !baseURL.isEmpty else {
            throw PGArborError(message: "baseURL must not be empty", exitCode: -1, stdout: "", stderr: "", sqlState: nil)
        }
        try validateBranchName(branch)

        let hashParts = baseURL.split(separator: "#", maxSplits: 1, omittingEmptySubsequences: false)
        let withoutHash = String(hashParts[0])
        let hash = hashParts.count > 1 ? "#" + String(hashParts[1]) : ""

        let queryParts = withoutHash.split(separator: "?", maxSplits: 1, omittingEmptySubsequences: false)
        let withoutQuery = String(queryParts[0])
        let query = queryParts.count > 1 ? "?" + String(queryParts[1]) : ""

        guard let schemeRange = withoutQuery.range(of: "://") else {
            throw PGArborError(message: "invalid PostgreSQL URL: missing scheme separator '://'", exitCode: -1, stdout: "", stderr: "", sqlState: nil)
        }
        let rest = withoutQuery[schemeRange.upperBound...]
        let authority: String
        let rawDB: String
        if let slashIdx = rest.firstIndex(of: "/") {
            authority = String(withoutQuery[..<slashIdx])
            rawDB = String(rest[rest.index(after: slashIdx)...])
        } else {
            authority = withoutQuery
            rawDB = ""
        }

        let decodedDB = rawDB.isEmpty ? "postgres" : (rawDB.removingPercentEncoding ?? rawDB)
        let baseDB: String
        if let atIdx = decodedDB.lastIndex(of: "@") {
            let prefix = String(decodedDB[..<atIdx])
            baseDB = prefix.isEmpty ? "postgres" : prefix
        } else {
            baseDB = decodedDB.isEmpty ? "postgres" : decodedDB
        }

        let allowed = CharacterSet.alphanumerics.union(CharacterSet(charactersIn: "-._~"))
        let encodedDB = baseDB.addingPercentEncoding(withAllowedCharacters: allowed) ?? baseDB
        let encodedBranch = branch.addingPercentEncoding(withAllowedCharacters: allowed) ?? branch
        return "\(authority)/\(encodedDB)%40\(encodedBranch)\(query)\(hash)"
    }

    private func cliPath() -> String {
        if file.hasPrefix("/") || file.hasPrefix("\\") || file.range(of: #"^[A-Za-z]:"#, options: .regularExpression) != nil {
            return file
        }
        return "./\(file)"
    }

    private static func nextSeq() -> UInt64 {
        seqLock.lock()
        defer { seqLock.unlock() }
        ephemeralSeq += 1
        return ephemeralSeq
    }

    private static func validateBranchName(_ name: String) throws {
        guard !name.isEmpty, !name.hasPrefix("-") else {
            throw PGArborError(message: "invalid branch name: \(name)", exitCode: -1, stdout: "", stderr: "", sqlState: nil)
        }
        for scalar in name.unicodeScalars {
            if scalar.value < 0x20 || scalar.value == 0x7f {
                throw PGArborError(message: "branch name contains control characters", exitCode: -1, stdout: "", stderr: "", sqlState: nil)
            }
        }
    }

    private static func environmentValue(_ name: String, in env: [String: String]) -> String? {
        if let exact = env[name] {
            return exact
        }
        let target = name.lowercased()
        guard let key = env.keys.sorted().first(where: { $0.lowercased() == target }) else {
            return nil
        }
        return env[key]
    }

    private static func windowsExecutableExtensions(from pathext: String?) -> [String] {
        let allowed: Set<String> = ["exe", "com", "cmd", "bat"]
        let rawExts = (pathext ?? ".EXE;.COM;.CMD;.BAT")
            .split(separator: ";")
            .map { String($0).trimmingCharacters(in: .whitespaces) }
            .filter { ext in
                guard !ext.isEmpty else { return false }
                let normalized = ext.hasPrefix(".") ? String(ext.dropFirst()).lowercased() : ext.lowercased()
                return allowed.contains(normalized)
            }
            .map { ext in ext.hasPrefix(".") ? ext : "." + ext }
        var seen = Set<String>()
        let deduped = rawExts.filter { seen.insert($0.lowercased()).inserted }
        let exeExts = deduped.filter { $0.lowercased() == ".exe" }
        let comExts = deduped.filter { $0.lowercased() == ".com" }
        let scriptExts = deduped.filter {
            let lower = $0.lowercased()
            return lower == ".cmd" || lower == ".bat"
        }
        return (exeExts.isEmpty ? [".exe"] : exeExts) + comExts + scriptExts
    }

    private static func splitWindowsPath(_ raw: String) -> [String] {
        var entries: [String] = []
        var current = ""
        var inQuotes = false
        var unclosedPrefix = ""
        var unclosedTail = ""
        for ch in raw {
            if ch == "\"" {
                if inQuotes {
                    inQuotes = false
                    current = unclosedPrefix + unclosedTail
                    unclosedPrefix = ""
                    unclosedTail = ""
                } else {
                    inQuotes = true
                    unclosedPrefix = current
                    unclosedTail = ""
                }
            } else if ch == ";" && !inQuotes {
                entries.append(current.trimmingCharacters(in: .whitespaces))
                current = ""
            } else if inQuotes {
                unclosedTail.append(ch)
            } else {
                current.append(ch)
            }
        }
        if inQuotes {
            // Re-split an unclosed quoted tail on `;` so a stray quote cannot merge
            // and corrupt all remaining PATH segments.
            let parts = unclosedTail.split(separator: ";", omittingEmptySubsequences: false)
            if let first = parts.first {
                entries.append((unclosedPrefix + first).trimmingCharacters(in: .whitespaces))
                for part in parts.dropFirst() {
                    entries.append(part.trimmingCharacters(in: .whitespaces))
                }
            }
        } else {
            entries.append(current.trimmingCharacters(in: .whitespaces))
        }
        return entries
    }

    private final class DataBox: @unchecked Sendable {
        var data = Data()
    }

    private func runCLI(_ args: [String], stdin: String? = nil) throws -> String {
        let process = Process()
        #if !os(Windows)
        process.executableURL = URL(fileURLWithPath: "/usr/bin/env")
        process.arguments = ["--", binary, "--json"] + args
        #else
        let fm = FileManager.default
        let resolvedURL: URL
        if binary.contains("\\") || binary.contains("/") || binary.range(of: #"^[A-Za-z]:"#, options: .regularExpression) != nil {
            resolvedURL = URL(fileURLWithPath: binary)
        } else {
            let env = ProcessInfo.processInfo.environment
            let pathEntries = Self.splitWindowsPath(Self.environmentValue("PATH", in: env) ?? "")
            let orderedExts = Self.windowsExecutableExtensions(from: Self.environmentValue("PATHEXT", in: env))
            let binaryExt = URL(fileURLWithPath: binary).pathExtension.lowercased()
            let hasKnownExt = binaryExt == "exe" || binaryExt == "com" || binaryExt == "cmd" || binaryExt == "bat"
            var found: URL?
            var nativeFallback: URL?
            var scriptFallback: URL?
            for dir in pathEntries where !dir.isEmpty {
                let dirURL = URL(fileURLWithPath: dir)
                let direct = dirURL.appendingPathComponent(binary)
                let directExt = direct.pathExtension.lowercased()
                if directExt == "exe" && fm.isExecutableFile(atPath: direct.path) {
                    found = direct
                    break
                }
                if !hasKnownExt {
                    for ext in orderedExts {
                        let withExt = dirURL.appendingPathComponent(binary + ext)
                        if fm.isExecutableFile(atPath: withExt.path) {
                            let candidateExt = withExt.pathExtension.lowercased()
                            if candidateExt == "exe" {
                                found = withExt
                                break
                            } else if candidateExt == "com" {
                                if nativeFallback == nil {
                                    nativeFallback = withExt
                                }
                            } else if candidateExt == "cmd" || candidateExt == "bat" {
                                if scriptFallback == nil {
                                    scriptFallback = withExt
                                }
                            }
                        }
                    }
                }
                if found != nil {
                    break
                }
                if fm.isExecutableFile(atPath: direct.path) {
                    if directExt == "com" {
                        if nativeFallback == nil {
                            nativeFallback = direct
                        }
                    } else if directExt == "cmd" || directExt == "bat" {
                        if scriptFallback == nil {
                            scriptFallback = direct
                        }
                    }
                }
            }
            guard let match = found ?? nativeFallback ?? scriptFallback else {
                throw PGArborError(message: "could not locate executable '\(binary)' in PATH", exitCode: -1, stdout: "", stderr: "", sqlState: nil)
            }
            resolvedURL = match
        }
        let ext = resolvedURL.pathExtension.lowercased()
        if ext == "cmd" || ext == "bat" {
            throw PGArborError(
                message: "refusing to execute Windows batch script '\(resolvedURL.path)' via cmd.exe; specify a .exe binary directly",
                exitCode: -1,
                stdout: "",
                stderr: "",
                sqlState: nil
            )
        }
        if ext != "exe" && ext != "com" {
            throw PGArborError(
                message: "refusing to execute non-executable Windows file '\(resolvedURL.path)'; specify a .exe or .com binary directly",
                exitCode: -1,
                stdout: "",
                stderr: "",
                sqlState: nil
            )
        }
        process.executableURL = resolvedURL
        process.arguments = ["--json"] + args
        #endif

        let outPipe = Pipe()
        let errPipe = Pipe()
        process.standardOutput = outPipe
        process.standardError = errPipe

        // Write non-empty stdin to a private 0600 temp file so >64 KB inputs never deadlock pipes or trigger SIGPIPE.
        var tempStdinURL: URL?
        var stdinReadHandle: FileHandle?
        var inPipe: Pipe?
        defer {
            try? stdinReadHandle?.close()
            if let url = tempStdinURL {
                try? FileManager.default.removeItem(at: url)
            }
        }
        if let stdin = stdin, let data = stdin.data(using: .utf8), !data.isEmpty {
            let url = FileManager.default.temporaryDirectory.appendingPathComponent("pgarbor-stdin-\(UUID().uuidString)")
            guard FileManager.default.createFile(atPath: url.path, contents: nil, attributes: [.posixPermissions: 0o600]) else {
                throw PGArborError(message: "failed to create temporary stdin file", exitCode: -1, stdout: "", stderr: "", sqlState: nil)
            }
            tempStdinURL = url
            let writeHandle = try FileHandle(forWritingTo: url)
            try writeHandle.write(contentsOf: data)
            try writeHandle.close()
            let handle = try FileHandle(forReadingFrom: url)
            stdinReadHandle = handle
            process.standardInput = handle
        } else {
            let pipe = Pipe()
            inPipe = pipe
            process.standardInput = pipe
        }

        try process.run()
        try? inPipe?.fileHandleForWriting.close()

        let outBox = DataBox()
        let errBox = DataBox()
        let group = DispatchGroup()
        let queue = DispatchQueue.global(qos: .userInitiated)
        let outHandle = outPipe.fileHandleForReading
        let errHandle = errPipe.fileHandleForReading

        group.enter()
        queue.async {
            outBox.data = outHandle.readDataToEndOfFile()
            group.leave()
        }
        group.enter()
        queue.async {
            errBox.data = errHandle.readDataToEndOfFile()
            group.leave()
        }
        group.wait()
        process.waitUntilExit()

        let stdout = String(data: outBox.data, encoding: .utf8) ?? ""
        let stderr = String(data: errBox.data, encoding: .utf8) ?? ""
        guard process.terminationStatus == 0 else {
            let trimmedErr = stderr.trimmingCharacters(in: .whitespacesAndNewlines)
            var msg = trimmedErr.isEmpty ? stdout.trimmingCharacters(in: .whitespacesAndNewlines) : trimmedErr
            var sqlState: String?
            if let data = msg.data(using: .utf8),
               let obj = (try? JSONSerialization.jsonObject(with: data)) as? [String: Any] {
                let errObj = (obj["error"] as? [String: Any]) ?? obj
                if let code = errObj["sqlstate"] as? String {
                    sqlState = code
                }
                if let parsedMsg = errObj["message"] as? String {
                    msg = parsedMsg
                }
            }
            throw PGArborError(message: msg, exitCode: process.terminationStatus, stdout: stdout, stderr: stderr, sqlState: sqlState)
        }
        return stdout
    }

    private func runJSON(_ args: [String], stdin: String? = nil) throws -> [String: Any] {
        let raw = try runCLI(args, stdin: stdin).trimmingCharacters(in: .whitespacesAndNewlines)
        guard !raw.isEmpty, let data = raw.data(using: .utf8) else {
            return [:]
        }
        guard let obj = try JSONSerialization.jsonObject(with: data) as? [String: Any] else {
            throw PGArborError(message: "invalid JSON returned by pgarbor CLI", exitCode: 0, stdout: raw, stderr: "", sqlState: nil)
        }
        return obj
    }
}

package io.pgarbor;

import java.io.ByteArrayOutputStream;
import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStream;
import java.net.URLEncoder;
import java.nio.charset.StandardCharsets;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.List;
import java.util.Objects;
import java.util.concurrent.atomic.AtomicLong;

/**
 * Zero-dependency starter SDK for PGArbor wrapping the local {@code pgarbor --json} CLI
 * and providing Wave 30 branch-routing URL helpers.
 *
 * <p>Requires Java 17+ and a matching {@code pgarbor} binary in {@code PATH} (or passed explicitly).
 * For high-throughput queries, route JDBC/pgjdbc to {@link #branchUrl(String, String)}.
 */
public final class PGArbor {
    private static final AtomicLong EPHEMERAL_SEQ = new AtomicLong(0);

    private final Path file;
    private final String branch;
    private final String binary;

    public PGArbor(Path file) {
        this(file, "main", "pgarbor");
    }

    public PGArbor(Path file, String branch) {
        this(file, branch, "pgarbor");
    }

    public PGArbor(Path file, String branch, String binary) {
        this.file = Objects.requireNonNull(file, "file must not be null");
        validateBranchName(branch);
        this.branch = branch;
        this.binary = (binary == null || binary.isBlank()) ? "pgarbor" : binary;
    }

    public Path file() {
        return file;
    }

    public String branch() {
        return branch;
    }

    public String binary() {
        return binary;
    }

    /** Creates the database file with its initial {@code main} branch. */
    public String init() {
        return runCli(null, "init", cliPath());
    }

    /** Forks a new branch from this handle's branch and returns a handle bound to it. */
    public PGArbor fork(String name) {
        validateBranchName(name);
        runCli(null, "branch", "create", name, "--from=" + branch, "--db", cliPath());
        return new PGArbor(file, name, binary);
    }

    /** Deletes a branch (retained tombstone). */
    public void deleteBranch(String name) {
        validateBranchName(name);
        runCli(null, "branch", "delete", name, "--yes", "--db", cliPath());
    }

    /** Returns raw JSON output from {@code pgarbor --json branch list}. */
    public String listBranchesJson() {
        return runCli(null, "branch", "list", "--db", cliPath());
    }

    /** Returns raw JSON output from {@code pgarbor --json branch diff}. */
    public String diffJson(String name, String against) {
        validateBranchName(name);
        List<String> args = new ArrayList<>(List.of("branch", "diff", name, "--db", cliPath()));
        if (against != null && !against.isEmpty()) {
            validateBranchName(against);
            args.add("--against=" + against);
        }
        return runCli(null, args.toArray(String[]::new));
    }

    /** Resets {@code name} to match {@code target}'s head. */
    public void resetBranch(String name, String target) {
        validateBranchName(name);
        validateBranchName(target);
        runCli(null, "branch", "reset", name, "--to-branch=" + target, "--yes", "--db", cliPath());
    }

    /** Executes trusted SQL on this branch via stdin and returns raw JSON output. */
    public String queryJson(String sql) {
        Objects.requireNonNull(sql, "sql must not be null");
        return runCli(sql, "exec", cliPath(), "--branch=" + branch, "--command-stdin");
    }

    /** Returns raw JSON output from {@code pgarbor --json status}. */
    public String statusJson() {
        return runCli(null, "status", cliPath());
    }

    /** Returns raw JSON output from {@code pgarbor --json doctor}. */
    public String doctorJson() {
        return runCli(null, "doctor", cliPath());
    }

    /**
     * Runs {@code action} on an isolated ephemeral copy-on-write branch and always deletes it
     * afterwards, even if {@code action} throws.
     */
    public <T> T withEphemeralBranch(String prefix, ThrowingFunction<PGArbor, T> action) throws Exception {
        Objects.requireNonNull(action, "action must not be null");
        String safePrefix = (prefix == null) ? "ephemeral" : prefix;
        validateBranchName(safePrefix);
        String name = safePrefix + "-" + ProcessHandle.current().pid() + "-" + EPHEMERAL_SEQ.incrementAndGet();
        PGArbor scratch = fork(name);
        try {
            return action.apply(scratch);
        } finally {
            deleteBranch(name);
        }
    }

    /** Rewrites a PostgreSQL URL to route to {@code branch} via {@code database%40branch}. */
    public static String branchUrl(String baseUrl, String branch) {
        if (baseUrl == null || baseUrl.isBlank()) {
            throw new IllegalArgumentException("baseUrl must not be empty");
        }
        validateBranchName(branch);

        String withoutHash = baseUrl;
        String hash = "";
        int hashIdx = baseUrl.indexOf('#');
        if (hashIdx >= 0) {
            withoutHash = baseUrl.substring(0, hashIdx);
            hash = baseUrl.substring(hashIdx);
        }
        String withoutQuery = withoutHash;
        String query = "";
        int queryIdx = withoutHash.indexOf('?');
        if (queryIdx >= 0) {
            withoutQuery = withoutHash.substring(0, queryIdx);
            query = withoutHash.substring(queryIdx);
        }
        int schemeIdx = withoutQuery.indexOf("://");
        if (schemeIdx < 0) {
            throw new IllegalArgumentException("invalid PostgreSQL URL: missing scheme separator '://'");
        }
        String rest = withoutQuery.substring(schemeIdx + 3);
        int slashIdx = rest.indexOf('/');
        String authority = slashIdx >= 0 ? withoutQuery.substring(0, schemeIdx + 3 + slashIdx) : withoutQuery;
        String rawDb = slashIdx >= 0 ? rest.substring(slashIdx + 1) : "";
        String decodedDb = rawDb.isEmpty() ? "postgres" : java.net.URLDecoder.decode(rawDb.replace("+", "%2B"), StandardCharsets.UTF_8);
        int atIdx = decodedDb.lastIndexOf('@');
        String baseDb = atIdx >= 0 ? decodedDb.substring(0, atIdx) : decodedDb;
        if (baseDb.isEmpty()) {
            baseDb = "postgres";
        }
        return authority + "/" + encodeSegment(baseDb) + "%40" + encodeSegment(branch) + query + hash;
    }

    /** Appends {@code -c pgarbor.branch=<branch>} as a JDBC/libpq {@code options} query parameter. */
    public static String branchJdbcUrl(String jdbcUrl, String branch) {
        if (jdbcUrl == null || !jdbcUrl.startsWith("jdbc:postgresql://")) {
            throw new IllegalArgumentException("expected jdbc:postgresql:// URL");
        }
        validateBranchName(branch);
        for (int i = 0; i < branch.length(); i++) {
            char c = branch.charAt(i);
            if (Character.isWhitespace(c) || c < 0x20 || c == 0x7f) {
                throw new IllegalArgumentException(
                        "branch name must not contain whitespace or control characters for JDBC options mode");
            }
        }
        String withoutHash = jdbcUrl;
        String hash = "";
        int hashIdx = jdbcUrl.indexOf('#');
        if (hashIdx >= 0) {
            withoutHash = jdbcUrl.substring(0, hashIdx);
            hash = jdbcUrl.substring(hashIdx);
        }
        String sep = withoutHash.contains("?") ? "&" : "?";
        String opt = encodeSegment("-c pgarbor.branch=" + branch);
        return withoutHash + sep + "options=" + opt + hash;
    }

    private String cliPath() {
        if (file.isAbsolute()) {
            return file.toString();
        }
        return "." + java.io.File.separator + file.toString();
    }

    private String runCli(String stdin, String... args) {
        List<String> cmd = new ArrayList<>(args.length + 2);
        cmd.add(binary);
        cmd.add("--json");
        cmd.addAll(List.of(args));

        ProcessBuilder pb = new ProcessBuilder(cmd);
        Process proc = null;
        try {
            proc = pb.start();
            final Process p = proc;
            final String[] outHolder = new String[]{""};
            final String[] errHolder = new String[]{""};
            final IOException[] outErr = new IOException[1];
            final IOException[] errErr = new IOException[1];

            Thread outThread = new Thread(() -> {
                try {
                    outHolder[0] = readAll(p.getInputStream());
                } catch (IOException e) {
                    outErr[0] = e;
                }
            }, "pgarbor-stdout");
            outThread.setDaemon(true);

            Thread errThread = new Thread(() -> {
                try {
                    errHolder[0] = readAll(p.getErrorStream());
                } catch (IOException e) {
                    errErr[0] = e;
                }
            }, "pgarbor-stderr");
            errThread.setDaemon(true);

            outThread.start();
            errThread.start();

            IOException stdinErr = null;
            try (OutputStream out = proc.getOutputStream()) {
                if (stdin != null && !stdin.isEmpty()) {
                    out.write(stdin.getBytes(StandardCharsets.UTF_8));
                }
            } catch (IOException e) {
                stdinErr = e;
            }

            int rc = proc.waitFor();
            outThread.join();
            errThread.join();
            String stdout = outHolder[0];
            String stderr = errHolder[0];
            if (rc != 0) {
                String msg = !stderr.isBlank() ? stderr.trim() : stdout.trim();
                throw new PGArborException("pgarbor exited with status " + rc + ": " + msg, rc, stdout, stderr);
            }
            if (stdinErr != null) {
                throw stdinErr;
            }
            if (outErr[0] != null) {
                throw outErr[0];
            }
            if (errErr[0] != null) {
                throw errErr[0];
            }
            return stdout;
        } catch (InterruptedException e) {
            Thread.currentThread().interrupt();
            throw new PGArborException("interrupted waiting for pgarbor CLI", -1, "", "", e);
        } catch (IOException e) {
            throw new PGArborException("failed to run pgarbor CLI: " + e.getMessage(), -1, "", "", e);
        } finally {
            if (proc != null && proc.isAlive()) {
                proc.destroyForcibly();
            }
        }
    }

    private static String readAll(InputStream in) throws IOException {
        ByteArrayOutputStream buf = new ByteArrayOutputStream();
        byte[] chunk = new byte[4096];
        int n;
        while ((n = in.read(chunk)) >= 0) {
            buf.write(chunk, 0, n);
        }
        return buf.toString(StandardCharsets.UTF_8);
    }

    private static String encodeSegment(String s) {
        return URLEncoder.encode(s, StandardCharsets.UTF_8).replace("+", "%20");
    }

    private static void validateBranchName(String name) {
        if (name == null || name.isEmpty() || name.startsWith("-")) {
            throw new IllegalArgumentException("invalid branch name: " + name);
        }
        for (int i = 0; i < name.length(); i++) {
            char c = name.charAt(i);
            if (c < 0x20 || c == 0x7f) {
                throw new IllegalArgumentException("branch name contains control characters");
            }
        }
    }

    @FunctionalInterface
    public interface ThrowingFunction<A, R> {
        R apply(A arg) throws Exception;
    }

    public static final class PGArborException extends RuntimeException {
        private final int exitCode;
        private final String stdout;
        private final String stderr;

        public PGArborException(String message, int exitCode, String stdout, String stderr) {
            super(message);
            this.exitCode = exitCode;
            this.stdout = stdout;
            this.stderr = stderr;
        }

        public PGArborException(String message, int exitCode, String stdout, String stderr, Throwable cause) {
            super(message, cause);
            this.exitCode = exitCode;
            this.stdout = stdout;
            this.stderr = stderr;
        }

        public int exitCode() {
            return exitCode;
        }

        public String stdout() {
            return stdout;
        }

        public String stderr() {
            return stderr;
        }
    }
}

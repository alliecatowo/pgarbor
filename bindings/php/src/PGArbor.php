<?php

declare(strict_types=1);

namespace PGArbor;

use InvalidArgumentException;
use RuntimeException;

/**
 * Exception raised when a PGArbor CLI invocation fails.
 */
final class PGArborException extends RuntimeException
{
    public function __construct(
        string $message,
        public readonly int $exitCode = -1,
        public readonly string $stdout = '',
        public readonly string $stderr = '',
        public readonly ?string $sqlState = null,
    ) {
        parent::__construct($message);
    }
}

/**
 * Zero-dependency starter SDK for PGArbor wrapping the local `pgarbor --json` CLI
 * and providing Wave 30 branch-routing URL helpers.
 */
final class PGArbor
{
    private static int $ephemeralSeq = 0;

    public function __construct(
        public readonly string $file,
        public readonly string $branch = 'main',
        public readonly string $binary = 'pgarbor',
    ) {
        if ($this->file === '') {
            throw new InvalidArgumentException('file must not be empty');
        }
        self::validateBranchName($this->branch);
    }

    public function init(): array
    {
        return $this->runJson(['init', $this->cliPath()]);
    }

    public function fork(string $name): self
    {
        self::validateBranchName($name);
        $this->runCli(['branch', 'create', $name, '--from=' . $this->branch, '--db', $this->cliPath()]);
        return new self($this->file, $name, $this->binary);
    }

    public function branches(): array
    {
        $report = $this->runJson(['branch', 'list', '--db', $this->cliPath()]);
        return $report['branches'] ?? [];
    }

    public function deleteBranch(string $name): void
    {
        self::validateBranchName($name);
        $this->runCli(['branch', 'delete', $name, '--yes', '--db', $this->cliPath()]);
    }

    public function diff(string $name, ?string $against = null): array
    {
        self::validateBranchName($name);
        $args = ['branch', 'diff', $name, '--db', $this->cliPath()];
        if ($against !== null && $against !== '') {
            self::validateBranchName($against);
            $args[] = '--against=' . $against;
        }
        return $this->runJson($args);
    }

    public function resetBranch(string $name, string $target): void
    {
        self::validateBranchName($name);
        self::validateBranchName($target);
        $this->runCli(['branch', 'reset', $name, '--to-branch=' . $target, '--yes', '--db', $this->cliPath()]);
    }

    public function query(string $sql): array
    {
        return $this->runJson(['exec', $this->cliPath(), '--branch=' . $this->branch, '--command-stdin'], $sql);
    }

    public function status(): array
    {
        return $this->runJson(['status', $this->cliPath()]);
    }

    public function doctor(): array
    {
        return $this->runJson(['doctor', $this->cliPath()]);
    }

    /**
     * Run a callback on an isolated ephemeral branch and always delete it afterwards.
     *
     * @template T
     * @param callable(self): T $callback
     * @return T
     */
    public function withEphemeralBranch(callable $callback, string $prefix = 'ephemeral'): mixed
    {
        self::validateBranchName($prefix);
        self::$ephemeralSeq += 1;
        $name = sprintf('%s-%d-%d', $prefix, getmypid(), self::$ephemeralSeq);
        $scratch = $this->fork($name);
        try {
            return $callback($scratch);
        } finally {
            $this->deleteBranch($name);
        }
    }

    /**
     * Rewrite a PostgreSQL URL to route to $branch using Wave 30 `database%40branch` syntax.
     */
    public static function branchUrl(string $baseUrl, string $branch): string
    {
        if ($baseUrl === '') {
            throw new InvalidArgumentException('baseUrl must not be empty');
        }
        self::validateBranchName($branch);

        [$withoutHash, $hash] = array_pad(explode('#', $baseUrl, 2), 2, null);
        [$withoutQuery, $query] = array_pad(explode('?', $withoutHash, 2), 2, null);
        $schemePos = strpos($withoutQuery, '://');
        if ($schemePos === false) {
            throw new InvalidArgumentException("invalid PostgreSQL URL: missing scheme separator '://'");
        }
        $rest = substr($withoutQuery, $schemePos + 3);
        $slashPos = strpos($rest, '/');
        if ($slashPos !== false) {
            $authority = substr($withoutQuery, 0, $schemePos + 3 + $slashPos);
            $rawDb = substr($rest, $slashPos + 1);
        } else {
            $authority = $withoutQuery;
            $rawDb = '';
        }

        $decodedDb = $rawDb === '' ? 'postgres' : rawurldecode($rawDb);
        $atPos = strrpos($decodedDb, '@');
        $baseDb = $atPos !== false ? substr($decodedDb, 0, $atPos) : $decodedDb;
        if ($baseDb === '') {
            $baseDb = 'postgres';
        }

        $out = $authority . '/' . rawurlencode($baseDb) . '%40' . rawurlencode($branch);
        if ($query !== null) {
            $out .= '?' . $query;
        }
        if ($hash !== null) {
            $out .= '#' . $hash;
        }
        return $out;
    }

    private function cliPath(): string
    {
        if (
            str_starts_with($this->file, '/')
            || str_starts_with($this->file, '\\')
            || preg_match('/^[A-Za-z]:[\\\\\/]/', $this->file) === 1
        ) {
            return $this->file;
        }
        return '.' . DIRECTORY_SEPARATOR . $this->file;
    }

    private static function validateBranchName(string $name): void
    {
        if ($name === '' || str_starts_with($name, '-')) {
            throw new InvalidArgumentException("invalid branch name: {$name}");
        }
        if (preg_match('/[\x00-\x1f\x7f]/', $name) === 1) {
            throw new InvalidArgumentException('branch name contains control characters');
        }
    }

    /**
     * @param list<string> $args
     */
    private function runCli(array $args, ?string $stdin = null): string
    {
        $cmd = array_merge([$this->binary, '--json'], $args);
        $descriptors = [
            0 => ['pipe', 'r'],
            1 => ['pipe', 'w'],
            2 => ['pipe', 'w'],
        ];
        $proc = proc_open($cmd, $descriptors, $pipes);
        if (!is_resource($proc)) {
            throw new PGArborException('failed to start pgarbor CLI');
        }
        foreach ($pipes as $pipe) {
            stream_set_blocking($pipe, false);
        }
        $write = [];
        $stdinData = $stdin ?? '';
        $stdinLen = strlen($stdinData);
        $stdinOffset = 0;
        if ($stdinLen > 0) {
            $write[] = $pipes[0];
        } else {
            fclose($pipes[0]);
        }
        $read = [1 => $pipes[1], 2 => $pipes[2]];
        $stdout = '';
        $stderr = '';
        while ($read !== [] || $write !== []) {
            $r = array_values($read);
            $w = array_values($write);
            $e = null;
            $ready = @stream_select($r, $w, $e, 1);
            if ($ready === false) {
                break;
            }
            foreach ($r as $stream) {
                $key = $stream === $pipes[1] ? 1 : 2;
                $chunk = fread($stream, 65536);
                if ($chunk === false || ($chunk === '' && feof($stream))) {
                    fclose($stream);
                    unset($read[$key]);
                } elseif ($key === 1) {
                    $stdout .= $chunk;
                } else {
                    $stderr .= $chunk;
                }
            }
            if ($w !== []) {
                $written = @fwrite($pipes[0], substr($stdinData, $stdinOffset, 65536));
                if ($written === false) {
                    fclose($pipes[0]);
                    $write = [];
                } else {
                    $stdinOffset += $written;
                    if ($stdinOffset >= $stdinLen) {
                        fclose($pipes[0]);
                        $write = [];
                    }
                }
            }
        }
        foreach ($read as $stream) {
            $key = $stream === $pipes[1] ? 1 : 2;
            $rest = (string) stream_get_contents($stream);
            if ($key === 1) {
                $stdout .= $rest;
            } else {
                $stderr .= $rest;
            }
            fclose($stream);
        }
        if ($write !== []) {
            fclose($pipes[0]);
        }
        $exitCode = proc_close($proc);

        if ($exitCode !== 0) {
            $msg = trim($stderr) !== '' ? trim($stderr) : trim($stdout);
            $sqlState = null;
            $decoded = json_decode($msg, true);
            if (is_array($decoded)) {
                $err = $decoded['error'] ?? $decoded;
                if (is_array($err) && (isset($err['sqlstate']) || isset($err['message']))) {
                    $sqlState = isset($err['sqlstate']) ? (string) $err['sqlstate'] : null;
                    $msg = isset($err['message']) ? (string) $err['message'] : $msg;
                }
            }
            throw new PGArborException($msg, $exitCode, $stdout, $stderr, $sqlState);
        }
        return $stdout;
    }

    /**
     * @param list<string> $args
     * @return array<string, mixed>
     */
    private function runJson(array $args, ?string $stdin = null): array
    {
        $raw = trim($this->runCli($args, $stdin));
        if ($raw === '') {
            return [];
        }
        $decoded = json_decode($raw, true);
        if (!is_array($decoded)) {
            throw new PGArborException('invalid JSON returned by pgarbor CLI', 0, $raw);
        }
        return $decoded;
    }
}

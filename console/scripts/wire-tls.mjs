// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import assert from "node:assert/strict";
import { execFileSync, spawn, spawnSync } from "node:child_process";
import { once } from "node:events";
import {
  chmodSync,
  mkdtempSync,
  readFileSync,
  rmSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { createInterface } from "node:readline";
import { setTimeout as delay } from "node:timers/promises";
import { randomBytes, X509Certificate } from "node:crypto";
import pg from "pg";

const bin = process.env.PGARBOR_BIN;
const dir = mkdtempSync(join(tmpdir(), "pgarbor-tls-"));
const cert = join(dir, "server.crt");
const password = randomBytes(18).toString("hex");
const opts = {
  cwd: dir,
  encoding: "utf8",
  timeout: 15000,
  env: {
    PATH: process.env.PATH,
    HOME: dir,
    PGCONNECT_TIMEOUT: "4",
    PGGSSENCMODE: "disable",
    PGSSLROOTCERT: cert,
    PGPASSWORD: password,
  },
  stdio: "pipe",
};
const cli = (...args) => execFileSync(bin, args, opts);
const db = "fixture.pga";
const serve = ["--json", "serve", db, "--port", "0"];
const scram = ["--auth", "scram-sha-256"];
const ca = ["-c", "ssl_ca_file=clients.crt"];
const tls = ["-c", "ssl=on"];
function rejected(args, pattern) {
  const run = spawnSync(bin, [...serve, ...args], opts);
  assert.ok(run.status > 0);
  assert.match(run.stderr + run.stdout, pattern);
}
async function withServer(args, test, encrypted = true) {
  const child = spawn(bin, [...serve, ...(encrypted ? tls : []), ...args], {
    ...opts,
    timeout: 45000,
  });
  const exit = once(child, "exit");
  try {
    const lines = createInterface({ input: child.stdout });
    const [line] = await Promise.race([
      once(lines, "line"),
      exit.then(() => {
        throw Error("TLS server did not start");
      }),
    ]);
    const { url, port } = JSON.parse(line);
    assert.equal(
      url,
      "postgres://postgres@127.0.0.1:" +
        port +
        "/postgres?sslmode=" +
        (encrypted ? "verify-full" : "disable"),
    );
    await test(url, port);
  } finally {
    child.kill("SIGTERM");
    const [status] = await exit;
    assert.equal(status, 0);
  }
}

async function checkStats(client, member = false) {
  const socket = client.connection.stream;
  const cert = member
    ? new X509Certificate(readFileSync(join(dir, "member.crt")))
    : null;
  const expected = {
    ssl: true,
    version: socket.getProtocol(),
    cipher: socket.getCipher().name,
    bits: socket.getCipher().name.includes("128") ? 128 : 256,
    client_dn: member ? "/CN=postgres" : null,
    client_serial: cert ? BigInt("0x" + cert.serialNumber).toString() : null,
    issuer_dn: member ? "/CN=clients" : null,
  };
  const view =
    "SELECT ssl, version, cipher, bits, client_dn, client_serial, issuer_dn FROM pg_stat_ssl WHERE pid = pg_backend_pid()";
  const activity =
    "SELECT ssl, sslversion AS version, sslcipher AS cipher, sslbits AS bits, ssl_client_dn AS client_dn, ssl_client_serial AS client_serial, ssl_issuer_dn AS issuer_dn FROM pg_stat_get_activity(pg_backend_pid())";
  assert.deepEqual((await client.query(view)).rows, [expected]);
  assert.deepEqual((await client.query(activity)).rows, [expected]);
  await client.query("SET ROLE disabled");
  assert.deepEqual((await client.query(view)).rows, []);
  assert.deepEqual((await client.query(activity)).rows, [
    Object.fromEntries(Object.keys(expected).map((k) => [k, null])),
  ]);
  await client.query("RESET ROLE");
  await client.query("SET ROLE observer");
  assert.deepEqual((await client.query(view)).rows, [expected]);
  assert.deepEqual((await client.query(activity)).rows, [expected]);
  await client.query("RESET ROLE");
}

async function exercise(minimum) {
  await withServer(
    [...scram, "-c", "ssl_min_protocol_version=" + minimum],
    async (url, port) => {
      const sql = (dsn, statement = "SELECT 42") =>
        execFileSync(
          "psql",
          ["-XAtw", "-v", "ON_ERROR_STOP=1", dsn, "-c", statement],
          opts,
        ).trim();
      assert.equal(
        sql(url, "SHOW ssl; SHOW ssl_library; SHOW ssl_min_protocol_version"),
        "on\nrustls\n" + minimum,
      );
      assert.equal(sql(url + "&channel_binding=require"), "42");
      assert.equal(sql(url + "&channel_binding=disable"), "42");
      assert.equal(
        sql(url + "&sslnegotiation=direct&channel_binding=require"),
        "42",
      );
      assert.equal(sql(url.replace("verify-full", "require")), "42");
      assert.throws(() => sql(url.replace("verify-full", "disable")));
      assert.throws(() => sql(url + "&sslrootcert=" + join(dir, "other.crt")));
      assert.throws(() =>
        sql(url.replace("127.0.0.1", "wrong.example") + "&hostaddr=127.0.0.1"),
      );
      if (minimum === "TLSv1.3")
        assert.throws(() => sql(url + "&ssl_max_protocol_version=TLSv1.2"));
      else
        assert.equal(
          sql(
            url + "&ssl_max_protocol_version=TLSv1.2&channel_binding=require",
          ),
          "42",
        );
      for (const branch of ["main", "preview"]) {
        const out = cli(
          "branch",
          "exec",
          branch,
          "--db",
          db,
          "--",
          "sh",
          "-ec",
          'case "$DATABASE_URL" in *sslmode=verify-full) ;; *) exit 9 ;; esac; PGCHANNELBINDING=require psql -XAtw "$DATABASE_URL" -c "SELECT 42"',
        );
        assert.equal(out.trim(), "42");
      }
      const client = new pg.Client({
        host: "127.0.0.1",
        port,
        database: "postgres",
        user: "postgres",
        password,
        enableChannelBinding: true,
        ssl: { ca: readFileSync(cert), maxVersion: minimum },
        connectionTimeoutMillis: 5000,
        query_timeout: 8000,
      });
      let offered;
      client.connection.once("authenticationSASL", (msg) => {
        offered = msg.mechanisms;
      });
      try {
        await client.connect();
        assert.deepEqual(offered, ["SCRAM-SHA-256-PLUS", "SCRAM-SHA-256"]);
        assert.equal(client.connection.stream.authorized, true);
        await checkStats(client);
        const findSession =
          "SELECT count(*) FROM pg_stat_ssl WHERE pid = " + client.processID;
        assert.equal(sql(url, findSession), "1");
        const otherBranch = cli(
          "branch",
          "exec",
          "preview",
          "--db",
          db,
          "--",
          "sh",
          "-ec",
          'psql -XAtw "$DATABASE_URL" -c "$1"',
          "check",
          findSession,
        );
        assert.equal(otherBranch.trim(), "0");
        await delay(250);
        const value = "x".repeat(180000);
        const { rows } = await client.query("SELECT $1::text AS payload", [
          value,
        ]);
        assert.equal(rows[0].payload === value, true);
      } finally {
        await client.end();
      }
      console.log(
        minimum,
        "verified psql upgrade and direct, SCRAM-PLUS, pg_stat_ssl, branch leases, idle and large pg frames passed",
      );
    },
  );
}

function issueClient(name, subject, issuer = "clients", usage = "clientAuth") {
  const run = (...args) => execFileSync("openssl", args, opts);
  run(
    "req",
    "-new",
    "-newkey",
    "rsa:2048",
    "-nodes",
    "-subj",
    subject,
    "-keyout",
    name + ".key",
    "-out",
    name + ".csr",
  );
  chmodSync(join(dir, name + ".key"), 0o600);
  writeFileSync(
    join(dir, "leaf.ext"),
    usage === "ca"
      ? "basicConstraints=critical,CA:TRUE,pathlen:0\nkeyUsage=critical,keyCertSign,cRLSign\n"
      : "basicConstraints=critical,CA:FALSE\nextendedKeyUsage=" + usage + "\n",
  );
  run(
    "x509",
    "-req",
    "-in",
    name + ".csr",
    "-CA",
    issuer + ".crt",
    "-CAkey",
    issuer + ".key",
    "-CAcreateserial",
    "-days",
    "1",
    "-extfile",
    "leaf.ext",
    "-out",
    name + ".crt",
  );
}

function makeLists() {
  for (const issuer of ["clients", "other", "replacement", "intermediate"]) {
    writeFileSync(join(dir, "index.txt"), "");
    writeFileSync(join(dir, "crlnumber"), "01\n");
    writeFileSync(
      join(dir, "ca.cnf"),
      `[ca]
default_ca = local
[local]
database = index.txt
certificate = ${issuer}.crt
private_key = ${issuer}.key
default_md = sha256
default_crl_days = 1
crlnumber = crlnumber
`,
    );
    const caCommand = (...args) =>
      execFileSync(
        "openssl",
        ["ca", "-batch", "-config", "ca.cnf", ...args],
        opts,
      );
    if (issuer === "clients") {
      caCommand("-revoke", "revoked.crt");
      caCommand(
        "-gencrl",
        "-out",
        "expired.pem",
        "-crl_lastupdate",
        "20000101000000Z",
        "-crl_nextupdate",
        "20000102000000Z",
      );
    }
    caCommand("-gencrl", "-out", issuer + ".pem");
    if (issuer === "clients") {
      caCommand("-revoke", "intermediate.crt");
      caCommand("-gencrl", "-out", "revoked-issuer.pem");
    }
  }
  const list = readFileSync(join(dir, "clients.pem"), "utf8");
  writeFileSync(join(dir, "duplicate.pem"), list + list);
  writeFileSync(
    join(dir, "bundle.pem"),
    list + readFileSync(join(dir, "intermediate.pem"), "utf8"),
  );
  writeFileSync(
    join(dir, "revoked-chain.pem"),
    readFileSync(join(dir, "revoked-issuer.pem"), "utf8") +
      readFileSync(join(dir, "intermediate.pem"), "utf8"),
  );
  writeFileSync(
    join(dir, "broken.pem"),
    "-----BEGIN X509 CRL-----\nAQID\n-----END X509 CRL-----\n",
  );
}

async function checkRules() {
  const file = join(dir, "pg_hba.conf");
  const hba = ["-c", "hba_file=pg_hba.conf"];
  const write = (text) => writeFileSync(file, text);
  rejected(hba, /hba_file/);
  write("host all all all reject\nhost all all 127.0.0.1/45 trust");
  rejected(hba, /line 2/);
  write(`# hostssl rules are skipped on plain TCP
hostssl all all all reject
hostnossl postgres postgres 127.0.0.1/32 scram-sha-256
local all all reject
host all all all trust
`);
  rejected([...hba, ...scram], /hba_file/);
  const query = (url, role, name, pass = password) =>
    execFileSync(
      "psql",
      [
        "-XAtw",
        url.replace("postgres@", role + "@"),
        "-c",
        "SELECT current_user",
      ],
      {
        ...opts,
        env: {
          ...opts.env,
          PGPASSWORD: pass,
          PGSSLCERT: name && join(dir, name + ".crt"),
          PGSSLKEY: name && join(dir, name + ".key"),
        },
      },
    ).trim();
  await withServer(
    [...hba, "--socket-dir", dir],
    async (url, port) => {
      assert.equal(query(url, "postgres"), "postgres");
      assert.throws(
        () => query(url, "postgres", undefined, "wrong"),
        /password authentication failed/,
      );
      assert.throws(
        () =>
          execFileSync(
            "psql",
            [
              "-XAtw",
              "-h",
              dir,
              "-p",
              String(port),
              "-U",
              "postgres",
              "-d",
              "postgres",
              "-c",
              "SELECT 1",
            ],
            opts,
          ),
        /pg_hba.conf rejects/,
      );
    },
    false,
  );
  write(`hostnossl all all all reject
hostssl postgres blocked 127.0.0.0/8 reject
hostssl postgres postgres 127.0.0.1/32 cert
hostssl postgres managed 127.0.0.1/32 scram-sha-256 clientcert=verify-full
hostssl postgres trusted 127.0.0.1/32 scram-sha-256 clientcert=verify-ca
hostssl postgres all ::1/128 reject
hostssl postgres all 127.0.0.1/32 scram-sha-256
`);
  rejected(hba, /require -c ssl=on/);
  rejected([...hba, ...tls], /ssl_ca_file/);
  rejected([...hba, ...tls, ...ca, "--clientcert", "verify-ca"], /hba_file/);
  await withServer(
    [...hba, ...ca, "-c", "ssl_crl_file=bundle.pem"],
    async (url) => {
      assert.equal(query(url, "postgres", "member", ""), "postgres");
      assert.throws(
        () => query(url, "postgres"),
        /certificate authentication failed/,
      );
      assert.throws(
        () => query(url, "postgres", "different"),
        /certificate authentication failed/,
      );
      assert.throws(() => query(url, "postgres", "revoked"));
      assert.equal(
        query(url + "&sslnegotiation=direct", "managed", "managed"),
        "managed",
      );
      assert.throws(
        () => query(url, "managed", "member"),
        /certificate authentication failed/,
      );
      assert.throws(
        () => query(url, "managed", "managed", "wrong"),
        /password authentication failed/,
      );
      assert.equal(query(url, "trusted", "member"), "trusted");
      assert.throws(
        () => query(url, "trusted"),
        /certificate authentication failed/,
      );
      assert.equal(query(url, "ordinary"), "ordinary");
      assert.throws(() => query(url, "blocked"), /pg_hba.conf rejects/);
      assert.throws(
        () => query(url.replace("/postgres?", "/other?"), "ordinary"),
        /no pg_hba.conf entry/,
      );
      const branch = [
        "branch",
        "exec",
        "preview",
        "--db",
        db,
        "--",
        "sh",
        "-ec",
        'psql -XAtw "$DATABASE_URL" -c "SHOW hba_file"',
      ];
      assert.throws(() => cli(...branch), /certificate authentication failed/);
      assert.equal(
        execFileSync(bin, branch, {
          ...opts,
          env: {
            ...opts.env,
            PGSSLCERT: join(dir, "member.crt"),
            PGSSLKEY: join(dir, "member.key"),
          },
        }).trim(),
        "pg_hba.conf",
      );
      write("host all all all reject");
      assert.equal(query(url, "ordinary"), "ordinary");
    },
  );
  await withServer(hba, async (url) => {
    assert.throws(() => query(url, "ordinary"), /pg_hba.conf rejects/);
  });
  console.log(
    "HBA first match, rejection, TLS, certificates, branch policy and restart passed",
  );
}

async function checkClients(mode, list) {
  const certOnly = mode === "cert";
  const policy = certOnly
    ? ["--auth", "cert"]
    : [...scram, "--clientcert", mode];
  const crl = list ? ["-c", "ssl_crl_file=" + list] : [];
  await withServer([...ca, ...policy, ...crl], async (url, port) => {
    const withClient = (name, hasPassword = !certOnly) => ({
      ...opts,
      env: {
        ...opts.env,
        PGPASSWORD: hasPassword ? password : undefined,
        PGSSLCERT: name && join(dir, name + ".crt"),
        PGSSLKEY: name && join(dir, name + ".key"),
      },
    });
    const query = (name, dsn = url, hasPassword) =>
      execFileSync(
        "psql",
        [
          "-XAtw",
          "-v",
          "ON_ERROR_STOP=1",
          dsn,
          "-c",
          "SHOW ssl_ca_file; SHOW ssl_crl_file; SELECT current_user",
        ],
        withClient(name, hasPassword),
      ).trim();
    if (list === "other.pem" || list === "replacement.pem") {
      assert.throws(() => query("member"));
      return;
    }
    const ok = "clients.crt\n" + (list ?? "") + "\npostgres";
    if (
      list === "intermediate.pem" ||
      list === "revoked-chain.pem" ||
      list === "clients.pem"
    ) {
      assert.throws(() => query("chained"));
      return;
    }
    assert.equal(query("chained"), ok);
    // Same role and CA, different serial. Only the configured CRL distinguishes them.
    if (list) {
      assert.throws(() => query("revoked"));
      assert.throws(() => query("revoked", url + "&sslnegotiation=direct"));
      assert.throws(() =>
        query("revoked", url + "&ssl_max_protocol_version=TLSv1.2"),
      );
    } else assert.equal(query("revoked"), ok);
    assert.equal(query("member"), ok);
    const requireBinding = () =>
      query("member", url + "&channel_binding=require");
    if (certOnly) assert.throws(requireBinding, /channel binding/i);
    else assert.equal(requireBinding(), ok);
    assert.equal(query("member", url + "&sslnegotiation=direct"), ok);
    assert.equal(
      query("member", url + "&ssl_max_protocol_version=TLSv1.2"),
      ok,
    );
    for (const invalid of [undefined, "foreign", "server-only"])
      assert.throws(() => query(invalid));
    if (certOnly) {
      for (const [role, expected] of [
        ["absent", /does not exist/],
        ["disabled", /not permitted to log in/],
      ]) {
        assert.throws(
          () => query(role, url.replace("postgres@", role + "@")),
          expected,
        );
      }
    }
    if (!certOnly) assert.throws(() => query("member", url, false));
    if (mode === "verify-ca") assert.equal(query("different"), ok);
    else {
      for (const invalid of ["different", "duplicate", "no-cn"]) {
        assert.throws(
          () => query(invalid),
          /certificate authentication failed/,
        );
      }
    }
    const branchArgs = [
      "branch",
      "exec",
      "preview",
      "--db",
      db,
      "--",
      "sh",
      "-ec",
      'psql -XAtw "$DATABASE_URL" -c "SELECT current_user"',
    ];
    assert.equal(
      execFileSync(bin, branchArgs, withClient("member")).trim(),
      "postgres",
    );
    assert.throws(() => execFileSync(bin, branchArgs, withClient(undefined)));
    if (list)
      assert.throws(() => execFileSync(bin, branchArgs, withClient("revoked")));
    const client = new pg.Client({
      host: "127.0.0.1",
      port,
      database: "postgres",
      user: "postgres",
      password: certOnly ? undefined : password,
      ssl: {
        ca: readFileSync(cert),
        cert: readFileSync(join(dir, "member.crt")),
        key: readFileSync(join(dir, "member.key")),
      },
      connectionTimeoutMillis: 5000,
      query_timeout: 8000,
    });
    try {
      await client.connect();
      await checkStats(client, true);
      assert.equal(
        (await client.query("SELECT current_user AS name")).rows[0].name,
        "postgres",
      );
    } finally {
      await client.end();
    }
    console.log(
      mode,
      list ?? "without CRL",
      "client certificate, chain, purpose, role policy, branch, direct and Node pg checks passed",
    );
  });
}
try {
  const signatures = {
    sha384: ["-sha384"],
    sha512: ["-sha512"],
    pss: [
      "-sha384",
      "-sigopt",
      "rsa_padding_mode:pss",
      "-sigopt",
      "rsa_pss_saltlen:digest",
    ],
    ecdsa: ["-sha256", "-pkeyopt", "ec_paramgen_curve:prime256v1"],
  };
  for (const name of [
    "server",
    "other",
    "clients",
    "replacement",
    ...Object.keys(signatures),
  ]) {
    execFileSync(
      "openssl",
      [
        "req",
        "-x509",
        "-newkey",
        name === "ecdsa" ? "ec" : "rsa:2048",
        ...(signatures[name] ?? ["-sha256"]),
        "-nodes",
        "-days",
        "1",
        "-subj",
        name === "other"
          ? "/CN=other"
          : ["clients", "replacement"].includes(name)
            ? "/CN=clients"
            : "/CN=localhost",
        "-addext",
        "subjectAltName=IP:127.0.0.1",
        "-addext",
        "basicConstraints=critical,CA:TRUE",
        "-out",
        name + ".crt",
        "-keyout",
        name + ".key",
      ],
      opts,
    );
    chmodSync(join(dir, name + ".key"), 0o600);
  }
  cli("init", db);
  execFileSync(bin, ["exec", db], {
    ...opts,
    input:
      "CREATE ROLE disabled NOLOGIN;\nCREATE ROLE observer NOLOGIN;\nGRANT pg_read_all_stats TO observer;\nALTER ROLE postgres PASSWORD '" +
      password +
      "';\n",
  });
  execFileSync(bin, ["exec", db], {
    ...opts,
    input: ["managed", "trusted", "ordinary", "blocked"]
      .map(
        (role) => "CREATE ROLE " + role + " LOGIN PASSWORD '" + password + "';",
      )
      .join("\n"),
  });
  cli("branch", "create", "preview", "--from", "main", "--db", db);
  rejected(["-c", "ssl_key_file=server.key"], /require -c ssl=on/);
  rejected([...tls, "-c", "ssl_key_file=other.key"], /mismatched/);
  rejected([...tls, "-c", "ssl_cert_file=missing.crt"], /ssl_cert_file/);
  rejected([...tls, "--socket-dir", dir], /TCP only/);
  rejected([...tls, "--transcript", "wire.jsonl"], /transcript/);
  chmodSync(join(dir, "server.key"), 0o644);
  rejected(tls, /must be private/);
  chmodSync(join(dir, "server.key"), 0o600);
  await withServer(
    [...scram, "--socket-dir", dir],
    async (url, port) => {
      const result = execFileSync(
        "psql",
        [
          "-XAtw",
          url,
          "-c",
          "SELECT ssl, version, cipher, bits, client_dn, client_serial, issuer_dn FROM pg_stat_ssl WHERE pid = pg_backend_pid()",
        ],
        opts,
      );
      assert.equal(result.trim(), "f||||||");
      const plaintext = execFileSync(
        "psql",
        [
          "-XAtw",
          url,
          "-c",
          "SELECT a.pid, a.usename, a.application_name, a.client_port FROM pg_stat_ssl s JOIN pg_stat_activity a USING (pid) WHERE NOT s.ssl AND a.client_port > 0",
        ],
        opts,
      );
      assert.match(plaintext.trim(), /^\d+\|postgres\|[^|]*\|\d+$/);
      const local = execFileSync(
        "psql",
        [
          "-XAtw",
          "-h",
          dir,
          "-p",
          String(port),
          "-U",
          "postgres",
          "-d",
          "postgres",
          "-c",
          "SELECT s.ssl, a.client_port, inet_client_port() IS NULL FROM pg_stat_ssl s JOIN pg_stat_activity a USING (pid) WHERE s.pid = pg_backend_pid()",
        ],
        opts,
      );
      assert.equal(local.trim(), "f|-1|t");
    },
    false,
  );
  await exercise("TLSv1.2");
  await exercise("TLSv1.3");
  for (const name of Object.keys(signatures)) {
    await withServer(
      [
        ...scram,
        "-c",
        "ssl_cert_file=" + name + ".crt",
        "-c",
        "ssl_key_file=" + name + ".key",
      ],
      async (url) => {
        const result = execFileSync(
          "psql",
          ["-XAtw", url + "&channel_binding=require", "-c", "SELECT 42"],
          {
            ...opts,
            env: { ...opts.env, PGSSLROOTCERT: join(dir, name + ".crt") },
          },
        );
        assert.equal(result.trim(), "42");
        console.log(name, "server certificate binding passed");
      },
    );
  }
  issueClient("disabled", "/CN=disabled");
  issueClient("absent", "/CN=absent");
  issueClient("member", "/CN=postgres");
  issueClient("managed", "/CN=managed");
  issueClient("revoked", "/CN=postgres");
  issueClient("different", "/CN=Postgres");
  issueClient("duplicate", "/CN=postgres/CN=postgres");
  issueClient("no-cn", "/O=PGArbor");
  issueClient("foreign", "/CN=postgres", "other");
  issueClient("server-only", "/CN=postgres", "clients", "serverAuth");
  rejected(["--auth", "cert"], /require -c ssl=on/);
  rejected([...tls, "--auth", "cert"], /ssl_ca_file/);
  rejected([...tls, ...ca], /--clientcert/);
  rejected(
    [...tls, ...ca, "--clientcert", "verify-ca"],
    /explicit password method/,
  );
  rejected(
    [...tls, ...ca, "--auth", "cert", "--clientcert", "verify-ca"],
    /already requires/,
  );
  rejected(
    [...tls, "--auth", "cert", "-c", "ssl_ca_file=member.key"],
    /ssl_ca_file/,
  );
  issueClient("intermediate", "/CN=intermediate", "clients", "ca");
  issueClient("chained", "/CN=postgres", "intermediate");
  writeFileSync(
    join(dir, "chained.crt"),
    readFileSync(join(dir, "chained.crt"), "utf8") +
      readFileSync(join(dir, "intermediate.crt"), "utf8"),
  );
  makeLists();
  rejected(["-c", "ssl_crl_file=clients.pem"], /require -c ssl=on/);
  rejected([...tls, "-c", "ssl_crl_file=clients.pem"], /--clientcert/);
  for (const invalid of [
    "missing.pem",
    "clients.crt",
    "expired.pem",
    "duplicate.pem",
    "broken.pem",
  ]) {
    rejected(
      [...tls, ...ca, "--auth", "cert", "-c", "ssl_crl_file=" + invalid],
      /ssl_crl_file/,
    );
  }
  await checkRules();
  await checkClients("cert");
  await checkClients("cert", "other.pem");
  await checkClients("cert", "clients.pem");
  await checkClients("cert", "intermediate.pem");
  await checkClients("cert", "revoked-chain.pem");
  // Same issuer name as the trusted CA but a different signing key.
  await checkClients("cert", "replacement.pem");
  for (const mode of ["cert", "verify-ca", "verify-full"])
    await checkClients(mode, "bundle.pem");
} finally {
  rmSync(dir, { recursive: true, force: true });
}

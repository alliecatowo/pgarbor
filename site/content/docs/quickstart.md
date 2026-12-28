+++
title = "Install and quickstart"
weight = 10
+++

Choose your platform on the [install page](/install/) to download the CLI, Python wheel, Node.js tarball or Docker image. Check the file in your browser or use the checksum command before installing. See the [installation guide](https://github.com/alliecatowo/pgarbor/tree/main/packaging) for checksums, architecture selection and container setup. To build from source you need
[Rust](https://rustup.rs) 1.97 or newer and a C toolchain. Linux and macOS are tested in CI.

## Install the CLI

```sh
cargo install --locked --git https://github.com/alliecatowo/pgarbor pgarbor-cli
pgarbor version
```

Or work from a clone, where the repository pins the toolchain for you:

```sh
git clone https://github.com/alliecatowo/pgarbor
cd pgarbor
mise install
mise exec -- cargo build --locked -p pgarbor-cli
export PATH="$PWD/target/debug:$PATH"
```

## Create a database

```sh
pgarbor init dev.pga
pgarbor exec dev.pga -c "CREATE TABLE notes(id int PRIMARY KEY, body text); INSERT INTO notes VALUES (1,'hello'),(2,'world'); SELECT * FROM notes;"
```

```text
CREATE TABLE
INSERT 0 2
 id | body
----+-------
  1 | hello
  2 | world
(2 rows)
```

## Branch it

```sh
pgarbor branch create feature --from main --db dev.pga
pgarbor exec dev.pga -b feature -c "INSERT INTO notes VALUES (3,'draft'); SELECT count(*) FROM notes"   # 3
pgarbor exec dev.pga -c "SELECT count(*) FROM notes"                                                  # 2
```

## Open a shell or serve it

```sh
pgarbor shell dev.pga
pgarbor serve dev.pga --port 5432
```

`serve` listens on `127.0.0.1` and prints a `postgres://` URL for your client. While it is running it
holds the file: `pgarbor exec` on the same file fails with "in use". Reach another branch with
[`branch exec`](/docs/branching/#point-a-client-at-a-branch), or stop the server.

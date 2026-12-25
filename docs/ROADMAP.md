# Roadmap

The issues hold the details and the progress. This page holds the order.

## 1. Match PostgreSQL 18.7

Every recorded PostgreSQL case passes, and real applications run without changes.
Progress: [PARITY.md](PARITY.md). This comes first.

## 2. Stretch goal: run existing PostgreSQL extensions

Load extensions that were compiled for PostgreSQL 18, such as pgvector and PostGIS, without rebuilding
them: [#136](https://github.com/alliecatowo/pgarbor/issues/136). It starts as soon as parity is reached.

## 3. Beyond PostgreSQL

- Features only a branching, single-file database can have:
  [#137](https://github.com/alliecatowo/pgarbor/issues/137)
- Speed, proven with public benchmarks: [#138](https://github.com/alliecatowo/pgarbor/issues/138)

## 4. Tools around it

- SDKs for every major language: [#139](https://github.com/alliecatowo/pgarbor/issues/139)
- Plugins for frameworks, test runners and developer tools:
  [#140](https://github.com/alliecatowo/pgarbor/issues/140)
- IDE extensions: [#141](https://github.com/alliecatowo/pgarbor/issues/141)
- A web dashboard for databases and branches: [#142](https://github.com/alliecatowo/pgarbor/issues/142)
- A new website and documentation: [#143](https://github.com/alliecatowo/pgarbor/issues/143)

[#144](https://github.com/alliecatowo/pgarbor/issues/144) tracks everything after parity.

## Hosted development environments

[Hosted service proposal and commit plan](HOSTED.md) explores managed preview branches for teams. The [local prototype](../cloud/) rehearses quotas and export. The [commercial roadmap](COMMERCIAL.md) tracks costs, proposed subscriptions and launch blockers. See [licensing](../LICENSING.md) for source availability.

### Agent tools

[Local plugins](../plugins/pgarbor/) support Codex and Claude Code. [Issue #240](https://github.com/alliecatowo/pgarbor/issues/240) tracks an interactive ChatGPT app with scoped access, branch exploration, SQL results and review flows.

### Platform engineering

[Competitive inventory and trust gates](PLATFORM.md) · [Run the private app](../cloud/) · [Coordinate multiple GitHub PRs](../cloud/README.md#resolve-github-revisions)

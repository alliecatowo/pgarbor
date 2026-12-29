# PGArbor for Ruby (Starter SDK)

Zero-dependency Ruby starter SDK wrapping the local `pgarbor --json` CLI and providing Wave 30 branch-routing URL helpers (`database%40branch`), plus an RSpec ephemeral branch helper.

> **Status:** Starter scaffolding (`#139`). Requires a matching `pgarbor` binary on `PATH` (or passed via `binary:`). For ActiveRecord/Sequel/pg wire queries, point `DATABASE_URL` at `PGArbor.branch_url(url, branch)`.

## Usage

```ruby
require 'pgarbor'

db = PGArbor::DB.new('orchard.pga')
db.init

routed = PGArbor.branch_url('postgres://postgres@127.0.0.1:5432/postgres', 'feat/login')

db.with_ephemeral_branch do |scratch|
  puts scratch.query('SELECT 1')
end
```

For RSpec, require `'pgarbor/rspec'` and include `PGArbor::RSpecHelper`.

## License

Distributed under [PolyForm Small Business 1.0.0](https://polyformproject.org/licenses/small-business/1.0.0).

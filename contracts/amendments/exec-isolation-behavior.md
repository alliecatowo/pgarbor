# Amendment: notices ahead of lock waits, and the queries behind them

- `ExecContext`'s `SessionEnv::notices` is `Rc<RefCell<Vec<PgError>>>`: the hook in
  `pgarbor_common::block_hook` drains it to the client before a lock wait, as PostgreSQL sends each
  notice when it is raised.
- `pgarbor::Session::set_notice_sink` is where those notices go (the wire layer installs it).
- `SessionServices` gains `notification_queue_usage` (default 0).
- `Interrupts::begin_exit` clears the signal that ends a session, so its cleanup can run.

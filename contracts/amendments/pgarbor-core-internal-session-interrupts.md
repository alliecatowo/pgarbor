# Internal session interrupts and safe snapshot waits

`Interrupts::set_parent` links a short-lived internal session to the calling session through a weak reference. Its polling checks also observe the caller's cancel, termination and statement deadline. Starting or finishing an internal statement does not reset the caller's interrupt state.

The serializable read-only deferrable wait exposes PostgreSQL's `IPC` / `SafeSnapshot` activity event while it waits for a safe snapshot.

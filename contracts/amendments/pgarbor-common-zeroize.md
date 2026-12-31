# Amendment: `pgarbor_common::secret` Volatile Zeroization Helpers

- **Date:** 2026-12-31 (Wave 101)
- **Crate:** `pgarbor-common` (public API)
- **Reason:** Consolidate 5 duplicate `unsafe { ptr::write_volatile(..., 0) }` + `SeqCst` compiler-fence scrubbing loops across `pgarbor-storage`, `pgarbor-exec`, `pgarbor-types`, and `pgarbor-wire` into a single audited helper, reducing workspace `unsafe_sites` from `214` to `210` (further to `207` with safe `File::try_lock()` in `pgarbor-cli`).

## Additions

New module `pgarbor_common::secret` with root re-exports:

- `pub fn zeroize_slice<T: Copy>(buf: &mut [T], zero: T)` (`#[inline(never)]`)
- `pub fn zeroize_bytes(bytes: &mut [u8])` (`#[inline(never)]`)

Both overwrite every element using volatile writes followed by `compiler_fence(Ordering::SeqCst)`.

No existing signatures, binary format, or SQL behavior changed.

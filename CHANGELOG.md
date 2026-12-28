# Changelog

## 0.1.1

The first standalone Apache-2.0 release of `oxi-audit` preserves the Rust API,
transaction settings and exact SQL checksums for migrations `0001` through
`0006` from 0.1.0. Run `Owner::install` to apply the new migration.

- `0007_harden_personal_key_bulk` replaces the capture trigger function in place.
  A key marked personal after tracking now blocks writes above 1,000 rows as well
  as smaller writes (`AL020`). Foreign-tenant refusal (`AL003`) takes precedence.
  A refused statement leaves no entries or summaries.
- The `Owner::strike` documentation explains the `READ COMMITTED` requirement.
  After re-tracking with a surrogate key, a strike removes the former key from
  `old_values` and `new_values`. Historical `subject_id` values stay sealed until
  rotation drops the expired monthly partitions.
- Distribution is through GitHub Releases only. Manual runs package artifacts
  with read-only access. The signed-tag workflow verifies SLSA provenance for
  the crate, third-party notices and checksums with `gh attestation verify`.

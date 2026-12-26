# Migrations

One file per significant data or configuration migration, named `YYYYMMDD-description.md`.

| Date | Migration | Summary |
|------|-----------|---------|
| 2026-11-22 | [dimse_to_jmix moves to DIMSE study collection](20261122-dimse-to-jmix-study-collection.md) | Replace the removed `dimse_to_jmix` upload options with `store_unit = "study"` on the `dicom_scp` endpoint and a `jmix_backend`. |

---
title: dimse_to_jmix moves to DIMSE study collection
description: How to change a dimse_to_jmix pipeline from middleware upload options to a study-mode dicom_scp endpoint and a jmix_backend.
status: active
updated: 2026-11-22
authors:
  - Christopher Skene
related:
  - adr/0002-dimse-study-collection.md
  - configuration/endpoints.md
  - configuration/backends.md
---

# dimse_to_jmix moves to DIMSE study collection

AURA-2419 moved study collection out of `dimse_to_jmix` and into the DIMSE adapter. [ADR 0002](../adr/0002-dimse-study-collection.md) gives the reasons.

## What changed

- `dimse_to_jmix` no longer stages instances or uploads the ZIP. It builds the package for a study and makes the ZIP the request body. The pipeline's backend sends it.
- The `dicom_scp` endpoint collects the study. Set `store_unit = "study"` on it.
- These `dimse_to_jmix` options are removed: `upstream_path`, `idle_ms`, `sweep_interval_ms` and `staging_subdir`. A config that sets one fails to load, and the error points here.
- A pipeline that uses `dimse_to_jmix` must have a `dicom_scp` endpoint with `store_unit = "study"`. Otherwise the config fails to load.
- Staged studies now live under `<storage>/dimse-studies/<pipeline>/`, not `<storage>/jmix-staging/`. Packages still go to `<storage>/jmix-store/`.

`skip_hashing` and `skip_listing` are unchanged.

## Before

```toml
[pipelines.dicom_to_jmix]
networks = ["default"]
endpoints = ["scp"]
backends = ["upstream"]
middleware = ["to_jmix"]

[endpoints.scp]
service = "dicom_scp"
[endpoints.scp.options]
local_aet = "HARMONY_SCP"
port = 11112
enable_store = true

[middleware.to_jmix]
type = "dimse_to_jmix"
[middleware.to_jmix.options]
upstream_path = "/api/jmix"
idle_ms = 3000

[backends.upstream]
service = "jmix_backend"
[backends.upstream.options]
base_url = "https://jmix.example.org"
```

## After

```toml
[pipelines.dicom_to_jmix]
networks = ["default"]
endpoints = ["scp"]
backends = ["upstream"]
middleware = ["to_jmix"]

[endpoints.scp]
service = "dicom_scp"
[endpoints.scp.options]
local_aet = "HARMONY_SCP"
port = 11112
enable_store = true
store_unit = "study"
study_idle_ms = 3000          # was dimse_to_jmix idle_ms

[middleware.to_jmix]
type = "dimse_to_jmix"

[backends.upstream]
service = "jmix_backend"
[backends.upstream.options]
base_url = "https://jmix.example.org"
path_prefix = "/api"          # the backend sends to <path_prefix>/jmix
```

## Steps

1. Add `store_unit = "study"` to the `dicom_scp` endpoint. Keep `enable_store = true`.
2. Move `idle_ms` to the endpoint as `study_idle_ms`. Drop `sweep_interval_ms` and `staging_subdir`.
3. Remove `upstream_path`. The backend sends a study to `<path_prefix>/jmix`. For the old default of `/api/jmix`, set `path_prefix = "/api"` on the `jmix_backend`.
4. Set `authentication` on the backend if the upstream needs a credential. Before, the upload sent the headers earlier middleware set. Now the backend applies its own rules (see [Backends](../configuration/backends.md)).
5. If the endpoint port uses DCMTK (`use_dcmtk_store` or `persistent_store_scp`), turn it off. DCMTK `storescp` runs no pipeline, so it cannot collect studies.
6. Run `harmony --validate-config` against the new config.

## Behaviour to expect

- The outgoing middleware chain and the store checks now run for each study upload.
- A failed upload is retried up to `study_max_attempts` times, then kept in `failed/`. It used to be logged and dropped.
- An access denial (`AccessDenied`) by the local `policies` middleware deletes the study without a retry. A `policies` rate limit, method or content-type refusal is retried. A 401, 403 or 429 from the upstream is retried like any other failure, then kept in `failed/`.
- `jmix_backend` streams the ZIP and waits up to 300 seconds for a POST. Set `timeout_secs` on the backend to change it.
- A study is now keyed by peer as well as StudyInstanceUID. Two senders of one study give two uploads.
- Policies now run once per study, not once per instance.
- Each uploaded package stays in `<storage>/jmix-store/`, where `jmix_builder` can serve it. Harmony does not remove old packages yet. Retention is a separate ticket.
- Studies staged by the old middleware under `jmix-staging/` are not picked up. Resend them, or package them by hand, before you upgrade.

---
title: "0002: C-STORE study collection belongs to the DIMSE adapter"
description: The DIMSE adapter collects a study's C-STORE instances and runs the pipeline once per study, so no middleware sends data outside the pipeline.
status: active
updated: 2026-11-22
type: ADR
authors:
  - Christopher Skene
related:
  - adr/0001-in-process-values.md
  - architecture/adapters.md
  - configuration/endpoints.md
  - migrations/20261122-dimse-to-jmix-study-collection.md
---

# 0002: C-STORE study collection belongs to the DIMSE adapter

- **Status:** accepted
- **Date:** 2026-11-22
- **Deciders:** Christopher Skene

## Context

A DIMSE sender stores a study as many C-STOREs, one instance each. Each C-STORE ran the pipeline once. A JMIX package needs the whole study, so `dimse_to_jmix` collected instances itself.

It kept the studies in a process-wide registry and ran its own background sweep. It told the executor to skip the backend for every C-STORE. When a study went idle, it built the ZIP and sent it with its own HTTP client (AURA-2419). That broke the pipeline model in several ways:

- The backend, the outgoing middleware chain and the response checks never ran for the upload.
- The sweep had no shutdown and was not restarted on a config reload.
- The registry lived in memory, so a restart lost every staged study.
- A failed upload was logged and never retried.

The architecture rule is that only protocol adapters call `PipelineExecutor::execute`. Middleware transforms the request. Backends send it.

## Decision

The DIMSE adapter collects the study and runs the pipeline once for it.

- A `dicom_scp` endpoint sets `store_unit = "study"` to opt in. The default, `"instance"`, keeps one pipeline run per instance.
- In study mode each C-STORE writes its instance into a per-study folder under `<storage>/dimse-studies/<pipeline>/`. The folder is keyed by a hash of the StudyInstanceUID, the peer IP and the calling AE title. The adapter answers the C-STORE once the file and its folder are synced to disk. A study holds at most `study_max_instances` instances. A C-STORE past that is refused with 0xA700.
- A sweep task in the adapter claims a study when no instance has arrived for `study_idle_ms` and no C-STORE for it is in progress, or when its first instance is older than `study_max_age_ms`. It locks the claim and runs the pipeline once with a `Store` command. The study folder reaches middleware and the backend as `RequestInProcess::local_study` (ADR 0001).
- The pipeline's result decides the outcome, through the same store checks as an instance. A success removes the claim. An access denial by the local `policies` middleware (`AccessDenied`) is final: the study is deleted and not retried. `policies` raises it for the IP allow and deny rules, for a deny rule of any type other than `rate_limit`, `method` and `content_type`, and when no allow rule matches. A `policies` rate limit, method or content-type refusal fails the run, which is retried and then kept in `failed/`. Only `policies` should raise these four errors (`AccessDenied`, `RateLimitExceeded`, `MethodDenied`, `ContentTypeDenied`). A middleware that raises `AccessDenied` on a study run deletes the study. A status from the upstream is never a denial, whatever it is. An upstream 401 or 403 is usually a credential mistake and a 429 passes, so deleting acknowledged studies on them would lose patient data. Any other failure keeps the claim and retries with exponential backoff. After `study_max_attempts` failures the claim moves to `failed/`. A run stopped by shutdown does not count as an attempt, and packaging that is still running keeps the claim locked until it finishes.
- `dimse_to_jmix` is stateless. It builds and indexes the package and records the ZIP in the claim. It leaves the request body alone. `jmix_backend` streams the ZIP from disk (`LocalStudyFolder::package_zip`), so a large study is never held in memory.

All collector state is on disk, so a restart resumes staged and claimed studies. The sweep task stops with the adapter, and a reload that changes the endpoint restarts it.

## Consequences

- One pipeline run covers a whole study. Policies, rate limits and other middleware run once per study, not once per instance. IP rules still apply to each association through `admit_peer`.
- A sender gets success for each C-STORE before its study's pipeline runs. A later failure cannot reach the sender. The study then waits in `.claimed/` for a retry, or in `failed/` for an operator. A failed study is never deleted, except after an access denial by the local `policies` middleware, which the owner chose to make final.
- The adapter sends a study at least once. A crash after a successful upload but before the claim is removed sends it again after the restart. A timeout does the same: the upstream may have stored the study before Harmony gave up waiting, and the retry sends it again.
- The idle time, or the maximum age, decides where one study ends. Instances that arrive after a claim start a second run for the same study. `study_idle_ms` must be longer than the longest transfer of a single instance. A C-STORE counts as in progress only once its data has fully arrived, so a slow instance that takes longer than the idle time can land after its study was claimed. It then starts a new study.
- Each uploaded package stays in `<storage>/jmix-store/`, where `jmix_builder` can serve it. Harmony does not remove old packages yet. Retention is a separate ticket.
- DCMTK `storescp` cannot serve a study-mode port, because it runs no pipeline. Config validation rejects that combination.

## Alternatives considered

- **Middleware dispatch.** `dimse_to_jmix` could call the executor itself to run the backend for a finished study. That adds a second way into the executor from middleware, which the architecture rule forbids.
- **Replay through the endpoint.** The middleware could feed the finished study back in as a new request through the `dicom_scp` endpoint. That needs a hidden entry point on the endpoint, and the request would skip the adapter's checks.
- **Two pipelines.** One pipeline could collect instances and a second could send studies, linked by a queue. This separates the concerns more cleanly but needs a new pipeline trigger. AURA-2661 tracks it.

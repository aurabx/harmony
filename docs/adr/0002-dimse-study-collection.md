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
- In study mode each C-STORE writes its instance into a per-study folder under `<storage>/dimse-studies/<pipeline>/`. The adapter answers the C-STORE once the file is on disk.
- A sweep task in the adapter claims a study when no instance has arrived for `study_idle_ms`. It runs the pipeline once with a `Store` command. The study folder reaches middleware as `RequestInProcess::local_study` (ADR 0001).
- The pipeline's result decides the outcome, through the same store checks as an instance. A success removes the claim. A failure keeps it and retries with exponential backoff. After `study_max_attempts` failures the claim moves to `failed/`.
- `dimse_to_jmix` is stateless. It builds the package and sets the ZIP as the request body. `jmix_backend` sends it.

All collector state is on disk, so a restart resumes staged and claimed studies. The sweep task stops with the adapter, and a reload that changes the endpoint restarts it.

## Consequences

- One pipeline run covers a whole study. Policies, rate limits and other middleware run once per study, not once per instance. IP rules still apply to each association through `admit_peer`.
- A sender gets success for each C-STORE before its study's pipeline runs. A later failure cannot reach the sender. The study then waits in `.claimed/` for a retry, or in `failed/` for an operator. A failed study is never deleted.
- The adapter sends a study at least once. A crash after a successful upload but before the claim is removed sends it again after the restart.
- The idle time decides where one study ends. Instances that arrive after a claim start a second run for the same study.
- DCMTK `storescp` cannot serve a study-mode port, because it runs no pipeline. Config validation rejects that combination.

## Alternatives considered

- **Middleware dispatch.** `dimse_to_jmix` could call the executor itself to run the backend for a finished study. That adds a second way into the executor from middleware, which the architecture rule forbids.
- **Replay through the endpoint.** The middleware could feed the finished study back in as a new request through the `dicom_scp` endpoint. That needs a hidden entry point on the endpoint, and the request would skip the adapter's checks.
- **Two pipelines.** One pipeline could collect instances and a second could send studies, linked by a queue. This separates the concerns more cleanly but needs a new pipeline trigger. AURA-2661 tracks it.

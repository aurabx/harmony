---
title: "0001: Values only this process sets live in an in-process bundle"
description: Host paths and other in-process facts travel in a serde-skipped bundle on each envelope, never in request or response data.
status: active
updated: 2026-11-09
type: ADR
authors:
  - Christopher Skene
related:
  - architecture/envelope-types.md
  - architecture/envelope-usage.md
  - security/overview.md
---

# 0001: Values only this process sets live in an in-process bundle

- **Status:** accepted
- **Date:** 2026-11-09
- **Deciders:** Christopher Skene

## Context

Harmony passes data between endpoints, middleware and backends in a `RequestEnvelope` or a `ResponseEnvelope`. Their `original_data` and `normalized_data` hold what a client or an upstream sent. Any JSON key in them can come from outside the process.

Some code needs a value that must never come from outside. The main case is a path on the Harmony host, such as the file the DIMSE adapter wrote for a C-STORE, or the folder a C-GET wrote its instances to.

Harmony used to carry these paths as keys in the body. Three times, code then opened a path that any client or upstream could set:

- AURA-2408: `dicom_scu_streaming` read the file named in a request's `file` key.
- AURA-2575: `dicomweb_bridge`, `jmix_builder` and the DIMSE SCP adapter read the folder named in a response's `folder_path` key.
- AURA-2464: `dimse_to_jmix` moved, and `dicom_to_dicomweb` read and sent upstream, the file named in a request's `file` key.

Each fix added its own typed field to an envelope. Each new field then had to be copied by hand wherever the executor rebuilds an envelope, and set in every struct literal.

## Decision

A value that only code in this process may set lives in an in-process bundle on the envelope:

- `RequestEnvelope::in_process` is a `RequestInProcess`. It holds `local_instance`, the DIMSE adapter's copy of a C-STORE instance.
- `ResponseEnvelope::in_process` is a `ResponseInProcess`. It holds `retrieved_folder`, the folder a `dicom_scu` C-GET or C-MOVE wrote to.

Three rules keep the bundle trusted:

1. Serde skips the bundle, so no JSON body can fill it.
2. Each value in it has a `pub(crate)` constructor. Only the code that created the file or folder calls it.
3. Code that needs such a value reads it from the bundle. It never reads a path from `original_data`, `normalized_data`, headers or metadata.

The executor gives the request middleware chain a copy of the request bundle, so middleware can read the instance. The backend gets the executor's own copy, so middleware cannot point it at another file. If middleware rewrites the request body, the backend gets no local instance and uses the new body.

The request body no longer carries the host path at all.

## Consequences

- A new value of this kind goes into the bundle, not onto the envelope. The executor and the envelope conversions carry it with no extra code. Struct literals set `in_process: Default::default()`.
- A request from an HTTP endpoint never has a local instance. Code that reads the bundle needs no protocol check to tell where a request came from.
- Middleware sends or stages the instance as the DIMSE adapter received it. A middleware earlier in the chain that changes `dataset` does not change it.
- A middleware can still set a value in the bundle for the middleware after it. Only crate code can build one, and no production middleware does. The constructors' doc comments say only the creating code may call them.
- No test that runs by default yet proves the DIMSE adapter attaches `local_instance` for every backend type. AURA-2639 tracks it.
- The DIMSE operation and success markers that middleware reads from response bodies have the same flaw. AURA-2637 tracks moving them into `ResponseInProcess`.

## Alternatives considered

- **One typed field per value on the envelope.** This was the state after AURA-2575. It works, but each new field must be copied by hand around the middleware chain. Forgetting one drops the value silently.
- **A protocol check in each reader**, such as `metadata.protocol == "dimse"`. Metadata can be written by middleware, and each reader must remember the check. The type makes the check impossible to forget.
- **Pass the instance bytes inline only**, as `part10_b64` does between Harmony instances. This is correct across hosts, but it holds every instance in memory. The `storage` backend streams large instances from the local file instead.

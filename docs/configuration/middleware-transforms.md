---
title: Transform Middleware
description: Reference for middleware that transforms or converts request and response data.
status: active
updated: 2026-11-22
type: Configuration
related:
  - configuration/middleware.md
---

# Transform Middleware

Reference for middleware that transforms or converts request and response data. This page is part of [Middleware](middleware.md).

## Transformation

### Transform (JOLT)
Applies JSON-to-JSON transformations using JOLT specifications. Supports configurable application on request/response sides with error handling options.

The transform works on JSON bodies only. A response with a text body, such as `text/html`, `text/plain` or `application/xml`, passes through unchanged. So does a body that is not valid JSON, even when its `Content-Type` says JSON. Do not rely on a response `transform` to remove data from a non-JSON response.

Harmony keeps a parsed copy of each spec file. This also applies to `metadata_transform`. Before each use, Harmony checks the file's modified time and size. It reads the file again only when one of them has changed. So an edited spec applies on the next request, with no reload. A failed read or parse is not kept, so a fixed spec applies on the next request too.

**Do not copy client data into `target_details.base_url`.** This applies to `transform` and `metadata_transform`. Harmony sends the target credential to whatever `base_url` holds, so a client that controls any part of it can receive that credential. No check in Harmony can tell a bad host from a good one. Use fixed values for `base_url`.

Client data in `target_details.uri` is safer, but it can still reach any path on the upstream. Harmony treats `uri` as a path on `base_url`, so it adds a leading `/` when one is missing. Harmony fails the request with an error, which the client sees as 502, when the path of `uri` holds a `.` or `..` segment. The check also covers percent-encoded forms such as `%2e%2e`, forms the URL parser would turn into a dot segment, and forms some upstreams resolve, such as `..%2f` and `..;/`. It does not limit the other paths on that host, so check client values in your own spec or with `path_filter`.

**Time limit and concurrency.** This applies to `transform` and `metadata_transform`. Each transform runs on a background thread, so a slow spec cannot stall other requests. Two limits apply:

- `timeout_ms` (integer, optional, default `10000`): the time limit for one transform, in milliseconds. It includes any wait for a free slot. It must be an integer from 1 to 300000 (5 minutes), or the config is rejected.
- The number of transforms running at once is capped at one less than the number of CPUs, and at least one, across all transform middleware in the process. The spare core keeps other routes and the management API responsive while every slot is busy. Up to four requests per slot may wait for one. A request that finds the queue full is turned away at once. Neither cap is configurable.

A request whose transform runs out of time, or is turned away, always fails, whatever `fail_on_error` says. HTTP clients get 503. DIMSE clients get 0xA701, or 0xA700 for a C-FIND.

A timed-out transform cannot be stopped. It keeps its slot until it finishes, so a burst of slow requests makes later transforms wait and then time out. That is intended: it keeps CPU use bounded instead of letting slow work pile up.

```toml
[middleware.my_transform.options]
spec_path = "my_spec.json"
timeout_ms = 5000
```

**Cloud Integration**: When configurations are sourced from Runbeam Cloud, transform specifications (JOLT files) are automatically downloaded before the configuration is applied. The gateway:
- Extracts transform IDs from middleware `spec_path` fields
- Downloads JOLT specifications from Runbeam Cloud Transform API
- Writes transform files to the configured `transforms_path` directory
- Overwrites existing transforms with the same ID
- Fails the config change if any transform download fails

This ensures that all referenced transform specifications are available before pipeline execution begins. For manual configurations, transform files must be provided separately in the transforms directory.

## Metadata Transform

Applies JOLT transformations to request metadata (the HashMap&lt;String, String&gt; in RequestDetails). This allows dynamic modification of metadata fields that control backend behavior.

Config keys:
- `spec_path` (string, required): Path to JOLT specification file
- `apply` (string, optional): When to apply - "left", "right", or "both" (default: "left")
- `fail_on_error` (bool, optional): Whether to fail request on transform errors (default: true). A timeout always fails the request.
- `timeout_ms` (integer, optional): Time limit for one transform in milliseconds (default: 10000). See the time limit section under Transform (JOLT).

Example:
```toml
[middleware.fhir_dimse_meta]
type = "metadata_transform"
[middleware.fhir_dimse_meta.options]
spec_path = "transforms/metadata_set_command.json"
apply = "left"
fail_on_error = true
```

Behavior:
- Converts metadata to JSON object for JOLT processing
- Only string-valued outputs from JOLT are written back to metadata
- Preserves existing metadata fields not modified by transform
- Common use case: setting the `Command` on the envelope to control backend operations. If the transform output includes a `command` field, it is deserialized back as a typed `Command`. See [commands.md](../architecture/commands.md).

## JMIX Builder

Builds JMIX envelopes from DICOM operation responses. Handles caching, indexing, and ZIP file creation for JMIX packages.

Config:
```toml
[middleware.jmix_builder]
type = "jmix_builder"
[middleware.jmix_builder.options]
# Performance optimization flags
skip_hashing = true   # Skip SHA256 hashing for faster processing
skip_listing = true   # Skip DICOM files from files.json manifest
```

**Configuration options:**
- `skip_hashing` (bool, optional, default: false): Skip SHA256 file hashing for faster processing
- `skip_listing` (bool, optional, default: false): Skip DICOM files from files.json manifest

**Left side behavior (request processing):**
- Processes GET/HEAD requests for JMIX endpoints (`/api/jmix/{id}`, `/api/jmix?studyInstanceUid=...`)
- Serves cached JMIX packages if they exist locally
- Returns manifest.json for manifest requests (`/api/jmix/{id}/manifest`)
- Sets `skip_backends=true` and response metadata when serving from cache
- Passes through to backends when no local package exists

**Right side behavior (response processing):**
- Detects successful DICOM "move"/"get" responses from a `dicom_scu` backend that wrote its instances to a local folder
- Takes the folder only from the backend itself. A `folder_path` key in a response body is ignored, so an upstream cannot make the middleware package or delete a local folder
- Creates JMIX packages under storage using jmix-rs builder
- Copies DICOM files from the backend folder into the package payload
- Writes manifest.json and metadata.json files
- Creates ZIP files for distribution
- Indexes packages by StudyInstanceUID for query lookup
- Cleans up temporary DICOM files after successful ZIP creation

This middleware is typically used with JMIX endpoints that bridge to DICOM backends, automatically converting DICOM responses into distributable JMIX packages.

## DICOMweb Bridge

Bridges DICOMweb HTTP requests (QIDO-RS/WADO-RS) to DICOM operations and converts responses back to DICOMweb format.

Config:
```toml
[middleware.dicomweb_bridge]
type = "dicomweb_bridge"
```

**Left side behavior (DICOMweb → DICOM):**
- Maps DICOMweb URLs to DICOM operations:
  - `/studies` → C-FIND at study level
  - `/studies/{study}/series` → C-FIND at series level  
  - `/studies/{study}/series/{series}/instances` → C-FIND at instance level
  - `/studies/{study}/series/{series}/instances/{instance}` → C-GET (WADO) or C-FIND (QIDO)
  - `/studies/.../metadata` → C-FIND with full metadata
  - `/studies/.../frames/{frames}` → C-GET for frame extraction
- Sets `envelope.command` with the appropriate `Operation` (e.g., `Query` for QIDO, `Retrieve` for WADO). See [commands.md](../architecture/commands.md).
- Converts query parameters to DICOM identifiers with hex tags
- Processes `includefield` parameter for attribute filtering
- Sets appropriate return keys based on query level and includefield
- Distinguishes between QIDO (JSON) and WADO (binary) based on Accept headers

**Right side behavior (DICOM → DICOMweb):**
- **QIDO responses**: Converts DICOM find results to DICOMweb JSON arrays
- **WADO metadata**: Returns filtered JSON metadata based on includefield
- **WADO-RS retrieve**: Creates a `multipart/related; type="application/dicom"` response over every retrieved file. This applies to study, series and instance retrieves.
- **WADO frames**: Decodes DICOM pixel data to JPEG/PNG images
- Handles both single-frame and multi-frame responses
- Supports content negotiation (Accept: image/jpeg, image/png)
- Provides proper error responses for unsupported transfer syntaxes

**Backend failures:**

A `dicom_scu` backend reports a failed C-FIND, C-GET or C-MOVE with `"success": false` in its response. This covers a PACS that cannot be reached, an association that is rejected, and a failure part way through. Any results received before the failure are dropped, because they are incomplete. The response's `error` field holds a fixed message such as `C-FIND failed`. The backend writes the real error to the server log.

Echo and store responses follow the same rule: `error` holds `C-ECHO failed` or `C-STORE failed`. No `dicom_scu` response names the PACS host, port or AE title. A STOW-RS store is not an upstream failure. The bridge turns its results into a Store Instances Response.

When the bridge sees such a failure, it stops the request with an upstream failure error.

- An HTTP client gets `502 Bad Gateway` with an empty body. This includes frame requests.
- The backend's error text stays in the server log. It often names hosts, ports and AE titles, so the client never sees it.
- If the bridge runs in a pipeline with a DIMSE endpoint, a C-FIND client gets status `0xA700` and a C-GET or C-MOVE client gets `0xA701`. See [DIMSE failure statuses](../integrations/dicom-dimse.md).

Other retrieve outcomes:

- WADO-RS study, series and instance retrieves through `dicom_scu` need filesystem storage. The backend then writes the retrieved files to a local folder and passes that folder to the bridge inside the process. Without it, the response is `500 Internal Server Error`.
- The bridge reads instance files only from the folder the `dicom_scu` backend made. A `folder_path` key in a backend response body is ignored, whatever else the body says. An HTTP upstream cannot make the bridge read a local directory.
- A retrieve that succeeds but matches no instances returns `404 Not Found` with an empty body. This applies to study, series, instance and frame requests.
- If the retrieved instances cannot be read, the client gets `500 Internal Server Error` with an empty body.
- A DIMSE retrieve that the bridge cannot turn into a DICOMweb response returns `500 Internal Server Error` with an empty body. This covers rendered and thumbnail requests, because server-side rendering is not implemented. It also covers bulkdata requests.

A DICOMweb HTTP backend sends no `operation` or `success` field. Its responses pass through unchanged, including rendered and thumbnail images. For such a backend, a frame retrieval failure returns `406 Not Acceptable` with a fixed message and no backend detail. STOW-RS keeps its own PS3.18 failure response.

**Features:**
- Full DICOMweb QIDO-RS and WADO-RS compliance
- Automatic DICOM tag name to hex conversion using dicom-rs StandardDataDictionary
- Support for multiple query parameter values
- Includefield filtering for bandwidth optimization
- Multipart response handling for bulk data
- Frame-level image extraction with format conversion

**Command integration**: The DICOM→DICOMweb middleware (reverse direction) reads the Command via `envelope.resolve_operation()` on the `ResponseEnvelope` to dispatch the correct response formatting.

This middleware enables DICOMweb endpoints to communicate with traditional DICOM PACS systems via DIMSE protocols.

## DICOM Flatten

Flattens standard DICOM JSON (PS3.18 `{vr, Value}` form) into simple tag-to-value pairs. Use it when a downstream transform or system wants plain values instead of the DICOM JSON structure. To convert back, use [DICOM Unflatten](#dicom-unflatten).

### Configuration

Config keys:
- `apply` (string, optional): which side to flatten. One of:
  - `"left"`: flatten the request on its way to the backend.
  - `"right"`: flatten the response on its way back to the client.
  - `"both"` (default): flatten both.

`apply` is case-insensitive. Any other value, or any other option key, rejects the config at load time.

### Example

```toml
[middleware.flatten_store]
type = "dicom_flatten"
[middleware.flatten_store.options]
apply = "left"  # Flatten the incoming C-STORE dataset only
```

### Behavior

**Request side (`left`):**
- Flattens the `dataset` field (C-STORE) or, if there is none, the `identifier` field (C-FIND and similar).
- Writes the result to both `original_data` and `normalized_data`, so the backend receives the flattened body.
- Leaves the request unchanged if neither field is present or flattening fails.

**Response side (`right`):**
- Flattens each item of a `matches` array, or the whole body if there is no `matches` array.
- Leaves the response unchanged if the body is not a JSON object.
- A JSON object body is always flattened, even if it is not DICOM JSON. Fields whose values are not objects are dropped, so `{"status": "ok"}` becomes `{}`. Use `apply = "left"` when the backend returns plain JSON.

**Flattening rules:**
- Tag ID maps to a scalar value, or to an array for multi-valued attributes.
- Person Name (PN): keeps the `Alphabetic` component.
- Sequences (SQ): each item is flattened recursively.
- An empty `Value` array becomes an empty string. A missing `Value` becomes `null`.
- VRs that the standard dictionary cannot supply (private or unknown tags) are kept in a `__vr_metadata__` field so unflatten can rebuild them.
- Example: `{"00100020": {"vr": "LO", "Value": ["PID123"]}}` becomes `{"00100020": "PID123"}`.

**Snapshot preservation:** before the first change, the original `normalized_data` is copied to `normalized_snapshot`.

### Use Cases

- Simplify DICOM data for frontend or API consumption.
- Feed DICOM datasets to a JOLT transform with simple paths.
- Round trips: flatten for processing, then unflatten for DICOM compliance.

## DICOM Unflatten

Rebuilds standard DICOM JSON from the flat form that [DICOM Flatten](#dicom-flatten) produces. VRs come from the standard dictionary, with `__vr_metadata__` as the fallback for private or unknown tags.

### Configuration

Config keys:
- `apply` (string, optional): `"left"` or `"both"` (default). Both values unflatten the request on its way to the backend. Unflatten does not change responses, so `"right"` is rejected at config load.

Any other option key rejects the config at load time.

### Example

```toml
[middleware.unflatten_request]
type = "dicom_unflatten"
```

### Behavior

- Converts the whole request `normalized_data` and writes it to both `original_data` and `normalized_data`.
- Fails the request if the body cannot be unflattened.
- Example: `{"00100020": "PID123"}` becomes `{"00100020": {"vr": "LO", "Value": ["PID123"]}}`.

## JSON Extractor

Ensures the request body is parsed as JSON into `normalized_data`. This is useful when subsequent middleware expects structured JSON data but the content type might not have triggered automatic parsing, or to guarantee `normalized_data` is populated.

Config:
```toml
[middleware.ensure_json]
type = "json_extractor"
# No options required
```

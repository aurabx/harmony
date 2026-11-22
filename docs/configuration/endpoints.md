---
title: Endpoints
description: Endpoint types (HTTP, FHIR, JMIX, DICOMweb, DIMSE) and their connection settings.
status: active
updated: 2026-11-22
type: Configuration
---

# Endpoints

Endpoints define protocol entry points into the Harmony pipeline. Each endpoint is associated with a **Service** that handles protocol-specific data conversion to/from the internal `Envelope` format.

> **Custom Services**: To create your own service types for endpoints, see [Extension Types](../architecture/extensions-types.md#service-factories).

## Architecture

Endpoints work with **Protocol Adapters** (see [adapters.md](../architecture/adapters.md)) to process requests:

```
Protocol Request → Protocol Adapter → Service (via Endpoint config) → RequestEnvelope → Pipeline
```

The endpoint configuration specifies:
- Which service type to use (e.g., `http`, `fhir`, `jmix`, `dicomweb`, `dicom`)
- Service-specific options (e.g., `path_prefix` for HTTP endpoints, `local_aet` for DICOM)
- How the service should construct request/response envelopes

## Request Body Size Limit

Every HTTP/1.1, HTTP/2 and HTTP/3 request body is read into memory before the pipeline runs. `proxy.content_limits.max_body_size` caps it, with a default of 10 MB (10,485,760 bytes). A request over the limit gets 413 Payload Too Large. Harmony rejects it on the declared `Content-Length` when there is one, and stops reading a chunked body as soon as it passes the limit.

An endpoint can set its own `max_body_size` in bytes. It replaces the global value for that endpoint only. Use it on endpoints that take large uploads, such as DICOMweb STOW-RS or JMIX:

```toml
[endpoints.dicomweb_in]
service = "dicomweb"
max_body_size = 1073741824  # 1 GiB for this endpoint only
[endpoints.dicomweb_in.options]
path_prefix = "/dicomweb"
```

The value must be at least 1024. A smaller value, globally or on an endpoint, fails config load. Both values reload with zero downtime.

Each buffered body costs several times its size in memory while the pipeline runs. Raise the limit only on the endpoints that need it.

## Connection Configuration

Endpoints can define connection details directly or reference a shared **Peer**.

### Using Peers (Recommended)

Define a peer in your main configuration and reference it from the endpoint.

**config.toml**:
```toml
[peers.hospital_a]
connection.host = "hospital-a.example.com"
connection.protocol = "dicom"
authentication = "hospital_a_auth"  # Bare key from [authentications]
```

A peer's `authentication` must be the bare key of an `[authentications]` entry. A reference that does not resolve stops the config from loading. See [Authentications](configuration-file.md#authentications).

**pipelines/main.toml**:
```toml
[endpoints.dicom_listener]
service = "dicom_scp"
peer_ref = "hospital_a"  # Inherits connection settings
```

### Direct Configuration

```toml
[endpoints.dicom_listener]
service = "dicom_scp"
[endpoints.dicom_listener.connection]
host = "0.0.0.0"
port = 11112
protocol = "dicom"
```

**Supported protocols**: `http`, `https`, `h3` (HTTP/3), `dicom` (DIMSE SCP), `fhir`, `jmix`.

**Experimental/Planned protocols**: `hl7v2`, `custom` (dynamic loading not yet implemented)

## Endpoint Types

### HTTP (Passthru)

A basic HTTP endpoint handled by `HttpAdapter`.

**Service behavior**:
- Accepts an HTTP request and converts it into a `RequestEnvelope`
- Takes a `ResponseEnvelope` and converts it into an HTTP response
- Preserves headers, query parameters, and body
- Sets a `Command` on the envelope based on the HTTP method (GET→Retrieve, POST→Store, PUT→Update, PATCH→Patch, DELETE→Delete, HEAD/OPTIONS→Ping). See [commands.md](../architecture/commands.md).

**Methods**: GET, HEAD, POST, PUT, PATCH, DELETE and OPTIONS all reach the pipeline, on `path_prefix` and on every path below it. The endpoint does not restrict methods. Use a `method` rule in the policies middleware to limit them (see [policies-middleware.md](policies-middleware.md)). The `echo` and `http_streaming` endpoints accept the same methods.

TRACE and CONNECT are not routed and get `405 Method Not Allowed`. TRACE reflects the request, including credential headers, back to the client. CONNECT asks for a raw TCP tunnel, which a pipeline cannot carry.

**Configuration**:
```toml
[endpoints.<name>]
service = "http"
[endpoints.<name>.options]
path_prefix = "/<some-path>"
```

**Example**: HTTP passthrough to backend
```toml
[endpoints.api_passthrough]
service = "http"
[endpoints.api_passthrough.options]
path_prefix = "/api"
```

**Paths**: the endpoint serves `path_prefix` and every path below it. `path_prefix` may contain parameters, such as `/v1/checkout/sessions/{id}/complete`. Endpoints on one network may overlap. The most specific endpoint serves each request, so an item endpoint at `/v1/orders/{id}` takes `/v1/orders/42` from a collection endpoint at `/v1/orders`. Two endpoints with the same path shape on one network fail config load. See [router.md](../architecture/router.md#http-route-matching) for the full rule.

### FHIR

Extends the HTTP endpoint with FHIR-specific handling.

**Service behavior**:
- Accepts an HTTP request and converts it into a `RequestEnvelope`
- Provides FHIR-aware request/response handling
- Takes a `ResponseEnvelope` and converts it into a FHIR-compliant HTTP response
- Sets a `Command` based on FHIR interaction type: search→Query, read→Retrieve, create→Store, `_search`→Query, metadata→Ping, and others. See [commands.md](../architecture/commands.md).

**Methods**: GET, HEAD, POST, PUT, PATCH, DELETE and OPTIONS on every path below `path_prefix`.

**Configuration**:
```toml
[endpoints.<name>]
service = "fhir"
[endpoints.<name>.options]
path_prefix = "/<some-path>"
```

**Example**: FHIR resource server
```toml
[endpoints.fhir_server]
service = "fhir"
[endpoints.fhir_server.options]
path_prefix = "/fhir"
```

### JMIX

JMIX endpoint registers a strict, fixed set of routes for the JMIX healthcare data exchange format.

**Service behavior**:
- Registers fixed routes under the configured `path_prefix`
- Handles JMIX data package operations
- Sets a `Command` based on method and route: GET-by-ID→Retrieve, GET-with-query→Query, POST→Store. See [commands.md](../architecture/commands.md).

**Supported routes** (under configured `path_prefix`):
- `GET {prefix}/api/jmix/{id}` - Retrieve JMIX package
- `GET {prefix}/api/jmix/{id}/manifest` - Retrieve package manifest
- `GET {prefix}/api/jmix?studyInstanceUid=...` - Query by Study Instance UID
- `POST {prefix}/api/jmix` - Create JMIX package

**Configuration**:
```toml
[endpoints.<name>]
service = "jmix"
[endpoints.<name>.options]
path_prefix = "/<some-path>"
```

**Example**: JMIX data exchange
```toml
[endpoints.jmix_exchange]
service = "jmix"
[endpoints.jmix_exchange.options]
path_prefix = "/data"
```

For development testing guidance, refer to the project's development documentation.

### DICOMweb

Provides DICOMweb QIDO-RS (Query), WADO-RS (Retrieve) and STOW-RS (Store) endpoints.

**Service behavior**:
- Accepts DICOMweb requests and converts them into `RequestEnvelope`.
- Sets a `Command` on each request from its method and route: QIDO-RS→Query, WADO-RS→Retrieve, STOW-RS→Store, DELETE→Delete. See [commands.md](../architecture/commands.md). The backend and middleware then carry out the operation.
- Answers `GET {path_prefix}/capabilities` itself, without calling a backend.
- Splits a `multipart/related` STOW-RS body into its `application/dicom` parts. A body it cannot parse gets 400 Bad Request.
- Returns 501 Not Implemented for a request on a registered route that it cannot classify. A path outside the routes below gets 404 from the router.

**Configuration**:
```toml
[endpoints.<name>]
service = "dicomweb"
[endpoints.<name>.options]
path_prefix = "/dicomweb"
```

**Supported routes**. The paths below use the example prefix `/dicomweb`. Replace it with your `path_prefix`.
- `GET /dicomweb/studies` - Query for studies (QIDO-RS)
- `GET /dicomweb/series` and `GET /dicomweb/instances` - Query across all studies (QIDO-RS)
- `GET /dicomweb/studies/{study_uid}/series` - Query for series (QIDO-RS)
- `GET /dicomweb/studies/{study_uid}/series/{series_uid}/instances` - Query for instances (QIDO-RS)
- `GET /dicomweb/studies/{study_uid}`, `.../series/{series_uid}` and `.../instances/{instance_uid}` - Retrieve a study, series or instance (WADO-RS)
- `GET /dicomweb/studies/{study_uid}/metadata` - Retrieve study metadata (WADO-RS)
- `GET /dicomweb/studies/{study_uid}/series/{series_uid}/metadata` - Retrieve series metadata (WADO-RS)
- `GET /dicomweb/studies/{study_uid}/series/{series_uid}/instances/{instance_uid}/metadata` - Retrieve instance metadata (WADO-RS)
- `GET /dicomweb/studies/{study_uid}/series/{series_uid}/instances/{instance_uid}/frames/{frame_numbers}` - Retrieve frames (WADO-RS)
- `GET .../rendered` and `GET .../thumbnail` at study, series and instance level - Rendered images and thumbnails (WADO-RS)
- `GET /dicomweb/bulkdata/{bulk_data_uri}` - Bulk data retrieval (WADO-RS)
- `POST /dicomweb/studies` and `POST /dicomweb/studies/{study_uid}` - Store instances (STOW-RS)
- `DELETE /dicomweb/studies/{study_uid}`, `.../series/{series_uid}` and `.../instances/{instance_uid}` - Delete
- `GET /dicomweb/capabilities` - The services this endpoint offers

**Example**: DICOMweb PACS interface
```toml
[endpoints.dicomweb_pacs]
service = "dicomweb"
[endpoints.dicomweb_pacs.options]
path_prefix = "/pacs"
```

#### STOW-RS response

STOW-RS uses `POST {path_prefix}/studies` and `POST {path_prefix}/studies/{study_uid}`. When the backend is `dicom_scu`, Harmony sends one C-STORE per instance. It then answers with the Store Instances Response from PS3.18 Section 10.5.3.

The pipeline must include the `dicomweb_bridge` middleware. It builds this response from the backend's results. Without it, the client gets the backend's internal JSON instead.

The response has the media type `application/dicom+json`. The status code reports the outcome:

| Status | Meaning |
|--------|---------|
| 200 OK | Every instance was stored. |
| 202 Accepted | Some instances were stored and some failed. |
| 409 Conflict | No instance was stored. |

The body is a DICOM JSON data set with these attributes:

- Referenced SOP Sequence (0008,1199) lists each stored instance. Each item holds the SOP Class UID (0008,1150) and SOP Instance UID (0008,1155).
- Failed SOP Sequence (0008,1198) lists each failed instance whose SOP Class UID and SOP Instance UID are both known. Each item holds both UIDs and a Failure Reason (0008,1197).
- Other Failures Sequence (0008,119A) holds a Failure Reason for each failure that cannot be tied to a known instance.
- Retrieve URL (0008,1190) is always present and always empty, at the top level and in each Referenced SOP item. Harmony cannot reliably know the public URL a client used, for example behind a reverse proxy.

Harmony uses two Failure Reasons:

| Failure Reason | When | Where it is listed |
|----------------|------|--------------------|
| 0x0110 (272), Processing failure | Harmony sent the instance and the PACS did not take it, or the connection failed. | Failed SOP Sequence. It goes in the Other Failures Sequence when either UID is unknown. That happens only for a single-body store of bare data set bytes whose UIDs Harmony could not read. |
| 0xC000 (49152), Cannot understand | Harmony could not read the part, so it never sent it. | Other Failures Sequence. A request with no instances at all also gets one such item and 409. |

Each part of a multipart STOW-RS request must be a DICOM Part 10 file with a SOP Class UID and a SOP Instance UID. Harmony does not send any other part to the PACS and lists it with 0xC000.

A STOW-RS request that is not `multipart/related` is stored as one instance. Its body may be a Part 10 file, or bare data set bytes that the SCU reads as Implicit VR Little Endian. The response has the same form, with one instance. An instance that was stored but whose UIDs Harmony could not read counts as stored for the status code. It is left out of the Referenced SOP Sequence, because an item there must carry both UIDs.

When the backend is a DICOMweb HTTP server, Harmony returns that server's response unchanged.

### DICOM SCP (Service Class Provider)

Provides DICOM DIMSE SCP endpoint for receiving incoming DICOM requests.

**Service behavior**:
- Accepts incoming DIMSE connections (C-FIND, C-MOVE, C-GET, C-ECHO, C-STORE)
- Converts DIMSE operations to `RequestEnvelope` via protocol adapter
- Sets a `Command` from the DIMSE operation type (find→Query, get/move→Retrieve, store→Store, echo→Ping). See [commands.md](../architecture/commands.md).
- Routes requests through the pipeline system
- Returns DIMSE responses to the calling SCU

**Configuration**:
```toml
[endpoints.<name>]
service = "dicom_scp"
[endpoints.<name>.options]
local_aet = "HARMONY_SCP"    # Local Application Entity Title (required)
bind_addr = "0.0.0.0"        # Bind address (default: 0.0.0.0)
port = 11112                  # Listen port (default: 11112)
enable_echo = true            # Enable C-ECHO (default: true)
enable_find = true            # Enable C-FIND (default: false)
enable_move = true            # Enable C-MOVE (default: false)
enable_get = true             # Enable C-GET (default: false)
enable_store = true           # Enable C-STORE (default: false)
storage_dir = "./tmp/dimse"  # Storage directory (optional)
max_dataset_bytes = 4294967296  # Largest instance accepted, in bytes (default: 4 GiB)
store_unit = "instance"       # "instance" or "study" (default: "instance")
# With store_unit = "study" only:
study_idle_ms = 3000          # Idle time that ends a study (default: 3000)
study_max_attempts = 5        # Pipeline runs before a study moves to failed/ (default: 5)
study_retry_base_ms = 1000    # Wait after the first failed run; doubles each time (default: 1000)
study_max_instances = 10000   # Most instances one study may hold (default: 10000)
study_max_age_ms = 3600000    # Claim a study this long after its first instance, even if busy (default: 3600000)
```

`max_dataset_bytes` limits the data set of one DIMSE message. A C-STORE carries one instance per message, so it is a limit on the size of one instance. Harmony aborts the association when a peer sends more.

It is not a limit on memory. Harmony holds each instance in memory and copies it several times while it stores it, and every open association can hold one instance. The default accepts large breast tomosynthesis instances. Set the option to the largest instance you expect, and size the host for several times that value for each concurrent sender. Lower it on a host with little memory.

Endpoints that share a listen address use the largest value among them. An endpoint that does not set the option counts with the default, so the listener goes below 4 GiB only when every endpoint on it sets a lower value. Harmony logs a warning when the values differ.

**Supported Operations**:
- `C-ECHO` - Connectivity test (enabled by default)
- `C-FIND` - Query for studies/series/images
- `C-MOVE` - Request dataset transfer to destination AET
- `C-GET` - Direct dataset retrieval
- `C-STORE` - Store incoming datasets

**Example**: DICOM Query/Retrieve SCP
```toml
[endpoints.dicom_qr_scp]
service = "dicom_scp"
[endpoints.dicom_qr_scp.options]
local_aet = "QR_SCP"
bind_addr = "0.0.0.0"
port = 11112
enable_echo = true
enable_find = true
enable_move = true
enable_get = true
storage_dir = "./data/dicom"
```

**Note**: The DICOM SCP endpoint uses the `DimseAdapter` protocol adapter, not HTTP. It listens on the configured port for incoming DIMSE associations.

### C-STORE Handling

When `enable_store` is set to `true`, Harmony accepts incoming DICOM objects (C-STORE requests).

1. **Reception**: The file is received and written to the configured storage backend (e.g., `./tmp/dimse/<uuid>.dcm`).
2. **Pipeline Execution**: Harmony executes the pipeline with a request payload containing metadata about the stored file.
3. **Response**: Once the pipeline executes successfully, a C-STORE Success status (0x0000) is returned to the caller.

**Pipeline Request Payload (JSON):**
```json
{
  "command": {
    "message_id": 1,
    "sop_class_uid": "1.2.840.10008.5.1.4.1.1.2",
    "priority": "MEDIUM",
    "direction": "REQUEST"
  },
  "dataset": { "00100020": { "vr": "LO", "Value": ["PID1"] } }
}
```

`dataset` is the instance as DICOM JSON. The body holds no path on this host.
The endpoint passes its stored copy of the Part 10 file to middleware and
backends inside the process, so a request can never name a file. See
[Envelope Types](../architecture/envelope-types.md#in-process-values).

Two more keys are present when the pipeline's backend is `dicom_scu` (also
under its legacy name `dicom`) or `dicom_scu_streaming`, or when it is `http_streaming_backend` behind the
`dicom_to_http` middleware: `part10_b64`, the Part 10 file in base64, and
`transfer_syntax_uid`. The two DICOM backends send the instance from
`part10_b64` to the PACS. See
[DICOM, Storage, and Echo Backends](backends-dicom-storage.md#dicom-scu-service-class-user) and
[DICOM Streaming Services](../architecture/dicom-streaming-services.md#c-store-requests).

This allows you to use middleware to process the file (e.g., extract metadata, forward to another system, or trigger a notification) after it has been safely stored.

### Study collection (`store_unit = "study"`)

With `store_unit = "study"`, the pipeline runs once for each study, not once for each instance. Use it for middleware that needs the whole study, such as `dimse_to_jmix`. The design is in [ADR 0002](../adr/0002-dimse-study-collection.md).

1. **Reception**: Each C-STORE writes its instance to `<storage>/dimse-studies/<pipeline>/staging/<key>/instances/<SOPInstanceUID>.dcm`. `<key>` is a hash of the StudyInstanceUID, the peer IP and the calling AE title. Two senders of the same study get separate studies, and no folder name holds the StudyInstanceUID. Harmony syncs the file and its folder to disk, then answers the C-STORE with success. The pipeline has not run yet.
2. **Collection**: A resend of the same instance with the same bytes counts as stored. A different instance under the same SOP Instance UID fails the C-STORE. A new instance that would take a study past `study_max_instances` is refused with status 0xA700 (Out of Resources) and is not stored.
3. **Pipeline Execution**: Harmony claims a study when no instance has arrived for `study_idle_ms` and no C-STORE for it is in progress. It also claims a study once its first instance is older than `study_max_age_ms`, even while instances still arrive. A later instance then starts a new study. Harmony moves the claimed study to `.claimed/<claim id>/` and runs the pipeline once, with a `Store` command. Middleware reads the study folder in the process (`local_study`, see [Envelope Types](../architecture/envelope-types.md#in-process-values)). The request body is `{"store_unit": "study", "instance_count": <n>}` and holds no path. Each claim is locked while it runs. A claim that stays locked for longer than ten idle times gets one WARN with its claim id.
4. **Outcome**:
   - A successful run removes the claim.
   - A study run never deletes data. A denied or failed study is kept in `failed/` for an operator to handle. A refusal by the local `policies` middleware (`AccessDenied`, `RateLimitExceeded`, `MethodDenied` or `ContentTypeDenied`) moves the study straight to `failed/`, because a retry would only repeat the refusal. Any other failure, including any status the upstream returns, is retried first. A 401, 403 or 429 from the upstream is not a refusal: it fails the run like any other error.
   - Any other failure keeps the claim and runs it again after `study_retry_base_ms`, then twice as long after each later failure, up to one hour. After `study_max_attempts` failed runs the study moves to `failed/<claim id>/` and Harmony logs an ERROR with the claim id, the failure kind and the status.
   - A run stopped by shutdown does not count as an attempt. It runs again after a restart.

Staged and claimed studies are on disk, so a restart resumes them. A staging folder that holds no instance is removed once it is idle. Harmony judges a staging folder empty only after it has moved it into `.claimed/`, so an instance that arrives meanwhile is kept as a claim. Harmony removes a folder by moving it into `done/` first, and clears `done/` at start. Logs name the claim id or staging key and the failure kind and status. They never show a UID or the receiver's error text.

`study_idle_ms` must be longer than the longest transfer of a single instance. A C-STORE counts as in progress only once its data has fully arrived, so a slow instance that takes longer than the idle time can land after its study was claimed. It then starts a new study.

Each uploaded package stays in `<storage>/jmix-store/`, where `jmix_builder` can serve it. Harmony does not remove old packages yet. Retention is a separate ticket.

Rules:

- `store_unit = "study"` needs `enable_store = true`.
- A pipeline can have one study-mode endpoint. Two study pipelines whose names give the same folder name are rejected.
- A study-mode endpoint must be the only endpoint on its listener (`bind_addr` and `port`) that enables C-STORE. Otherwise the config is rejected.
- A port served by DCMTK `storescp` (`use_dcmtk_store`) cannot have a study-mode endpoint, because `storescp` runs no pipeline.
- A study-mode pipeline cannot use a `storage` backend with `content = "dicom_part10"` or `dicom_to_dicomweb`. Both need a single C-STORE instance, which a study run does not have.
- The `study_*` options are rejected unless `store_unit = "study"`.
- The sender gets success before the study's pipeline runs, so a later failure cannot reach the sender. Watch `failed/` and the ERROR log.
- IP rules apply when each association opens. Other policies, such as rate limits, apply once per study.

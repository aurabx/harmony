---
title: Envelope Types
description: Field reference for RequestEnvelope, ResponseEnvelope, and ProtocolCtx.
status: active
updated: 2026-11-22
type: Architecture
related:
  - architecture/envelope.md
  - adr/0001-in-process-values.md
---

# Envelope Types

Field reference for RequestEnvelope, ResponseEnvelope, and ProtocolCtx. This page is part of [Envelope: Data Exchange Format](envelope.md).

## RequestEnvelope

The `RequestEnvelope` wraps incoming request data in a protocol-agnostic format.

### Structure

```rust
pub struct RequestEnvelope<T> {
    pub request_details: RequestDetails,
    pub backend_request_details: RequestDetails,
    pub target_details: Option<TargetDetails>,
    pub command: Option<Command>,
    pub original_data: T,
    pub normalized_data: Option<serde_json::Value>,
    pub normalized_snapshot: Option<serde_json::Value>,
    pub in_process: RequestInProcess,
}
```

### Fields

| Field | Type | Description |
|-------|------|-------------|
| `request_details` | `RequestDetails` | Metadata about the incoming request (method, URI, headers, etc.) |
| `backend_request_details` | `RequestDetails` | Request details for the backend call (may differ from incoming request) |
| `target_details` | `Option<TargetDetails>` | Backend target connection info (base_url, method, headers, metadata). Set by the pipeline before backend invocation. |
| `command` | `Option<Command>` | The intended operation for the backend, set by the endpoint or middleware. See [commands.md](commands.md). |
| `original_data` | `T` (generic) | Raw protocol payload (bytes, JSON, DICOM dataset, etc.) |
| `normalized_data` | `Option<serde_json::Value>` | JSON representation of `original_data` |
| `normalized_snapshot` | `Option<serde_json::Value>` | Pre-transform snapshot for debugging |
| `in_process` | `RequestInProcess` | Values that only code in this process sets. See [In-process values](#in-process-values). |

### RequestDetails

Contains protocol-agnostic request metadata:

```rust
pub struct RequestDetails {
    pub method: String,              // HTTP method, DIMSE operation, etc.
    pub uri: String,                 // Request path or identifier
    pub headers: HashMap<String, String>,
    pub cookies: HashMap<String, String>,
    pub query_params: HashMap<String, Vec<String>>,
    pub cache_status: Option<String>,
    pub metadata: HashMap<String, String>,  // Protocol-specific metadata
    pub content_metadata: Option<ContentMetadata>,
}
```

### TargetDetails

Contains backend target connection information, populated by the pipeline before backend invocation:

```rust
pub struct TargetDetails {
    pub base_url: String,
    pub method: String,
    pub uri: String,
    pub headers: HashMap<String, String>,
    pub cookies: HashMap<String, String>,
    pub query_params: HashMap<String, Vec<String>>,
    pub metadata: HashMap<String, String>,
}
```

**Common metadata keys**:
- `path`: Request subpath without leading slash (e.g., `"Patient/123"`)
- `path_with_query`: Subpath with query string (e.g., `"Patient/123?_count=5"`)
- `full_path`: Complete path with prefix and leading slash (e.g., `"/fhir/Patient/123"`)
- `dicom_operation`: DICOM operation string (e.g., `"find"`, `"store"`). Set by some adapters for informational purposes. Prefer using the typed `Command` on the envelope. See [commands.md](commands.md).
- `request_id`: Unique request identifier
- `protocol`: Source protocol (e.g., `http`, `dimse`, `hl7`)

### Path Handling

**Critical:** The `path` metadata field stores paths **without leading slashes**. Always use `path_utils::extract_path()` when constructing backend URLs.

```rust
use crate::models::services::path_utils::extract_path;

// ✅ CORRECT: Use extract_path() for URL construction
let path = extract_path(&envelope);  // Returns: "/Patient/123" (with slash)
let url = format!("{}{}", base_url, path);

// ❌ WRONG: Direct metadata access
let path = envelope.request_details.metadata.get("path").unwrap();
let url = format!("{}{}", base_url, path);  // Broken! Missing slash
```

**Path metadata fields:**

| Field | Format | Example | Purpose |
|-------|--------|---------|----------|
| `path` | No leading slash | `"Patient/123"` | Normalized subpath for comparisons |
| `path_with_query` | With leading slash | `"/Patient/123?_count=5"` | Full path with query params |
| `full_path` | With leading slash | `"/fhir/Patient/123"` | Complete path including prefix |

**Why no leading slash in `path`?**
- Consistency: Always normalized for string matching
- Safety: The `extract_path()` helper adds the slash when needed
- Clarity: Explicit about whether a path is a subpath or full path

**When to use each:**
- `extract_path()`: Backend URL construction (always use this!)
- `metadata["path"]`: String matching, routing logic (already normalized)
- `metadata["full_path"]`: Logging, debugging (shows complete request path)

## ResponseEnvelope

The `ResponseEnvelope` wraps response data returned from the pipeline.

### Structure

```rust
pub struct ResponseEnvelope<T> {
    pub response_details: ResponseDetails,
    pub original_data: T,
    pub normalized_data: Option<serde_json::Value>,
    pub in_process: ResponseInProcess,
}
```

### Fields

| Field | Type | Description |
|-------|------|-------------|
| `response_details` | `ResponseDetails` | Status code, headers, metadata |
| `original_data` | `T` (generic) | Response payload |
| `normalized_data` | `Option<serde_json::Value>` | JSON representation of response |
| `in_process` | `ResponseInProcess` | Values that only code in this process sets. See [In-process values](#in-process-values). |

## In-process values

Some values must never come from a request or a response body. A host path is the main case. Each envelope holds these in one bundle: `RequestInProcess` on the request and `ResponseInProcess` on the response.

- Serde skips the bundle, so no JSON body can fill it.
- Each value in it has a constructor that only code in this crate can call.
- Code that needs such a value reads it from the bundle, never from `normalized_data` or `original_data`.
- A new value of this kind goes into the bundle, not onto the envelope. [ADR 0001](../adr/0001-in-process-values.md) records why.

| Bundle | Field | Type | Set by | Read by |
|--------|-------|------|--------|---------|
| `RequestInProcess` | `local_instance` | `Option<LocalInstanceFile>` | The DIMSE adapter, for each C-STORE instance it receives | `dicom_to_dicomweb` and the `storage` backend with `content = "dicom_part10"` |
| `RequestInProcess` | `local_study` | `Option<LocalStudyFolder>` | The DIMSE adapter's study collector, once for each claimed study of a `store_unit = "study"` endpoint ([ADR 0002](../adr/0002-dimse-study-collection.md)) | `dimse_to_jmix` |
| `ResponseInProcess` | `retrieved_folder` | `Option<RetrievedFolder>` | The `dicom_scu` backend, for each C-GET or C-MOVE | `dicomweb_bridge`, `jmix_builder` and the DIMSE SCP adapter |

The executor gives the request middleware chain a copy of `RequestInProcess`, so middleware can read the local instance. The backend gets the executor's own copy, so middleware cannot point it at another file. If middleware rewrites the request body, the backend gets no local instance and uses the new body.

`LocalStudyFolder` gives two folders inside the study's claim. `instances_dir()` holds the study's Part 10 instances. `package_dir()` is where middleware may build a package. It survives a failed run, so `dimse_to_jmix` reuses its package on a retry. `package_zip()` gives the finished package's ZIP, from the record `dimse_to_jmix` keeps in `package_dir()`. `jmix_backend` streams that file from disk as the body of the study's Store, so a large study is never held in memory.

If middleware rewrites the request body, the backend gets no `local_study`, as it gets no `local_instance`, and sends the new body. `dimse_to_jmix` leaves the body alone for this reason.

`dicom_to_dicomweb` sends the instance, and `dimse_to_jmix` packages the study, as the DIMSE adapter received them. A middleware earlier in the chain that changes `dataset`, such as a `transform` that removes patient tags, does not change what they send. They do not de-identify the instance.

### ResponseDetails

```rust
pub struct ResponseDetails {
    pub status: u16,
    pub headers: HashMap<String, String>,
    pub metadata: HashMap<String, String>,
}
```

## ProtocolCtx

Provides protocol-specific context throughout the pipeline.

### Structure

```rust
pub struct ProtocolCtx {
    pub protocol: Protocol,           // HTTP, DIMSE, HL7, etc.
    pub payload: Vec<u8>,            // Raw protocol payload
    pub meta: HashMap<String, String>,
    pub attrs: serde_json::Value,    // Protocol-specific attributes
    pub command: Option<Command>,    // Typed operation, set by protocol adapters
}
```

### Protocol Enum

```rust
pub enum Protocol {
    Http,
    Dimse,
    Hl7,
    Custom(String),
}
```

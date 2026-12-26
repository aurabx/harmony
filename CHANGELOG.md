# Changelog

## [Unreleased]

### Security
- (AURA-2766) Rebuild Debian 13 images from a pinned `debian:trixie-slim` digest and `apt-get upgrade` so OpenSSL 3.5.10, glibc, perl and related security packages land. Bump `zip` to 9.7.1 (GHSA-gfq6-89vx-q4j7, GHSA-cm63-4mhh-887h), `quinn-proto` to 0.11.19, `zerovec` to 0.11.8, `zerovec-derive` to 0.11.5, `serde_json` to 1.0.157, `url` to 2.5.9 and `quinn-udp` to 0.5.16. Pin `actions/download-artifact` to v4.3.0 by SHA. Pin the Helm chart image tag to `0.12.3`. `curve25519-dalek` stays on 4.1.3: 5.1.0 is a major and `ed25519-dalek` 2.2 (via `jmix-rs`) requires `^4`.
- (AURA-2757) New `allowed_operations` option on the `dicom_scu` and `dicom_scu_streaming` backends. It limits which DIMSE operations a backend runs. Before, any HTTP client could choose the operation with the `x-dimse-op` header or the request path. A route meant for C-STORE would then run C-GET or C-FIND against the PACS and return the instances. An operation outside the list now gets 403 Forbidden, before Harmony contacts the PACS. The option is unset by default, which keeps every operation allowed. Set it on every DICOM backend an untrusted client can reach. See docs/configuration/backends-dicom-storage.md.
- (AURA-2664) Harmony now enforces `proxy.content_limits.max_body_size` on HTTP/1.1, HTTP/2 and HTTP/3 ingress. Before, the setting was ignored and every request body was read into memory with no limit. A body over the limit, or a declared `Content-Length` over it, now gets 413 Payload Too Large and is not read further.
- (AURA-2464) A request body can no longer name a file for `dimse_to_jmix` or `dicom_to_dicomweb` to open. Before, any request with a `Store` command reached them, including a POST to a `fhir` endpoint. `dimse_to_jmix` moved the file named in the body's `file` key into its staging folder, then zipped it and sent it upstream. `dicom_to_dicomweb` read that file and sent it upstream as STOW-RS. Both now read the instance only from the copy the DIMSE adapter passes inside the process. See docs/adr/0001-in-process-values.md.
- (AURA-2464) `dimse_to_jmix` now rejects a C-STORE whose StudyInstanceUID is `.` or `..`. Before, the study folder became the staging root or the storage root. The flush packaged that folder, sent it upstream and then deleted it.
- (AURA-2575) A backend response body can no longer name a local folder. Before, `dicomweb_bridge` returned the files in any `folder_path` an upstream sent, `jmix_builder` packaged and then deleted that folder, and a `dicom_scp` endpoint sent its files to the DICOM peer. The `dicom_scu` backend now passes its retrieve folder inside the process, and a `folder_path` in a body is ignored.
- (AURA-2629) Upgrade `harmony-jolt` from 0.7.0 to 0.10.0. JOLT error messages no longer copy request body data, which Harmony logged at ERROR (AURA-2571). `shift` array indexes taken from the body are now bounded, so one request can no longer exhaust memory (AURA-2568). A modifier run is limited to about 64 MiB of copied data (AURA-2604). A `shift` run is limited to about 64 MiB of keys and ancestor values copied from the body, so a long string under a wildcard can no longer hold a worker for seconds (AURA-2570).
- (AURA-2546) Upgrade `zip` to 9.x and `jmix-rs` to 0.3.3 for GHSA-m665-v7pm-7grj / CVE-2026-115905. Also move `quick-xml` to 0.41, `object_store` to 0.14 and `time` to 0.3.55 to clear their RustSec advisories.
- (AURA-2546) `POST /api/jmix` now rejects archives with symlinks, duplicate or conflicting names, absolute or drive-style paths, or mismatched local and central headers. Before, it stripped absolute paths and wrote symlink entries as plain files.

### Added
- (AURA-2664) `max_body_size` endpoint setting. It overrides `proxy.content_limits.max_body_size` for that endpoint, for example to let a DICOMweb or JMIX endpoint accept large uploads. See docs/configuration/endpoints.md.
- (AURA-2391) Native C-GET SCU on dicom-ul 0.10 with SCP/SCU role negotiation. Instances stream out as they are received; without an output directory nothing touches disk.
- (AURA-2391) `transfer_syntaxes` option on `dicom_scu_streaming` to choose the transfer syntaxes proposed for C-GET storage contexts.
- `content = "dicom_part10"` option on the `storage` backend. Behind a `dicom_scp` endpoint it writes each received C-STORE instance as a Part 10 file at `write_pattern`. It runs after the pipeline's middleware, so the backend does not write a C-STORE that `policies` denies. The endpoint hands the backend its working copy of the instance inside the process, and the backend uploads it in chunks, so instances up to the 4 GiB limit are not held in memory. It never reads the `file` path in the request body. A resend of identical bytes counts as stored, and different bytes at an existing path fail the store. See docs/configuration/backends.md.
- (AURA-2433) `forward_authorization` backend option. Set it to `true` to pass the client's `Authorization` header to the upstream when the backend has no authentication of its own. See docs/configuration/backends.md.

### Changed
- (AURA-2664) Breaking: request bodies over 10 MB now get 413 unless the limit is raised. This includes streaming pipelines (`http_streaming_backend`, `dicom_scu_streaming`), which also buffer the request body. Set `proxy.content_limits.max_body_size`, or `max_body_size` on the endpoint that takes large uploads. `max_body_size` below 1024 bytes now fails config load, globally or on an endpoint. Changing `proxy.content_limits.max_body_size` now reloads with zero downtime and no longer logs a restart WARN.
- (AURA-2424) Breaking: `dicom_flatten` and `dicom_unflatten` now reject an unknown option, or an `apply` value other than `left`, `right` or `both`, when the config loads. They also reject `authentication`. Before, every option was silently ignored. `dicom_unflatten` also rejects `apply = "right"`, because it does not change responses.
- (AURA-2424) `dicom_flatten` now honours `apply`. Before, it always flattened both the request and the response. A config with `apply = "left"` no longer flattens responses, and one with `apply = "right"` no longer flattens requests. The `dicom-ai` example in harmony-examples relied on the old behaviour and now sets `apply = "left"`.
- (AURA-2464) Breaking: the pipeline body a `dicom_scp` endpoint builds for a C-STORE no longer has a `file` key. It held the path of the instance on the Harmony host. A backend or upstream that read `file` from that JSON, for example behind `dicom_to_http` with the `http` backend, now gets no path. Middleware and backends in Harmony read the instance from the in-process copy. See docs/architecture/envelope-types.md.
- (AURA-2464) `dimse_to_jmix` now links or copies the instance into its staging folder. Before, it moved it. A C-STORE that did not come from the DIMSE adapter now fails in `dimse_to_jmix`. `dicom_to_dicomweb` passes such a request through unchanged.
- (AURA-2464) Middleware can now read the C-STORE instance through `RequestInProcess::local_instance`. `RequestEnvelope::local_instance` moved there, and `ResponseEnvelope::retrieved_folder` moved to `ResponseInProcess::retrieved_folder`. Code that builds an envelope as a struct literal must set `in_process` instead.
- (AURA-2575) `dicom_scu` C-GET and C-MOVE responses no longer include `folder_path`. With filesystem storage the folder is `<storage path>/dimse/<folder_id>`, or `./tmp/dimse/<folder_id>` when no storage is configured. With `persistent_store_scp` it is `<storage_dir>/<folder_id>`. Non-filesystem storage has no local retrieve folder. `folder_id` is still in the response.
- (AURA-2629) Breaking: JOLT behaviour follows harmony-jolt 0.8 to 0.10, which match Java JOLT more closely. A large `shift` or modifier transform that used to succeed can now fail when it passes the 64 MiB copy limit. `default` now writes array literals as arrays, where it wrote objects with index keys, and replaces `null` input values. `default` on a `null` result now returns the defaults, so a response spec whose `shift` matches nothing forwards the defaults instead of `null`. `modify-default-beta` and `modify-define-beta` no longer overwrite existing values. `@(n,...)` is an error when level `n` is missing from the input. `default` writes an empty object for an empty-object spec value, so `metadata_set_command.json` now sets `command.params` to `{}`. `remove` treats `*` in a key as a wildcard. In modifier specs, `*` walks arrays and literal keys run before `*`. The `fhir_to_dicom_params.json` sample now writes `"Value": []` for unset tags, where it wrote only `vr`. The C-FIND path treats both as return keys, so its queries do not change. See the harmony-jolt CHANGELOG for the full list.
- (AURA-2546) Building Harmony now requires Rust 1.88 or later.
- (AURA-2546) Extracted upload files are owner-only: directories 0700 and files 0600. Permissions stored in an upload are ignored.
- (AURA-2546) `POST /api/jmix` now rejects an archive with more than 1,000,000 entries, more than 256 GiB of declared uncompressed data, or an entry path over 4,096 bytes.
- (AURA-2546) XML bodies: a bare `&`, an unclosed reference, an unknown entity such as `&foo;` or an invalid character reference now fails the request. Before, the text in that element was silently emptied.
- (AURA-2391) `dimse::scp::QueryProvider` returns streams. The SCP sends C-GET, C-MOVE and C-FIND results to the client as the pipeline produces them instead of collecting the whole result first.
- (AURA-2391) dicom-rs crates upgraded from 0.9 to 0.10.
- DCMTK is now needed only for C-MOVE on the SCU side.
- Breaking for `dimse` crate users: every `dimse::scp::QueryProvider` method now takes `peer_addr: SocketAddr` as its first argument. It is the TCP address of the SCU that opened the association. A custom provider must add the argument.
- (AURA-2257) The `dimse_op` metadata key is gone. Harmony no longer writes it and no longer uses it. `dicom_scu`, `dicom_scu_streaming` and the `dicom_to_http` middleware take the DIMSE operation from the typed `Command`. A transform that set `target_details.metadata.dimse_op` must set `command` instead. `dicom_scu` and `dicom_scu_streaming` return an error when they find `dimse_op` in target or request metadata, so a stale pipeline fails visibly and does not fall back to the client's `x-dimse-op` header, the request path or the default. The `x-dimse-op` header between Harmony instances is unchanged.
- (AURA-2257) `dicom_to_http` now also rewrites DIMSE requests on the non-streaming path. It adds the `x-dimse-op`, `x-query-level`, `content-type` and `accept` headers. Before, it passed them through unchanged because only the streaming path set `dimse_op`. The `http` backend still picks the HTTP method from the `Command`, so a bridged C-FIND leaves as `GET`.
- (AURA-2408) Breaking: `dicom_to_http` in front of an `http_streaming_backend` now sends a C-STORE as the DICOM Part 10 file. Before, it posted the JSON `{command, dataset, file}`. A receiver other than Harmony that read that JSON must now read the Part 10 body. `dicom_to_http` with the `http` backend still posts that JSON, and it does not bridge a C-STORE to another Harmony. Since AURA-2464 the JSON is `{command, dataset}`, with no `file` key.
- (AURA-2467) A `dicom_scp` endpoint now answers a C-STORE with status `0xC000` whenever the pipeline's response body has `"success": false`, whatever the backend. This changes `dicom_scp` in front of the `dicom_scu` backend: those stores never reached the PACS and were answered with `0x0000`. The AURA-2476 fix below makes them reach the PACS. `mock_dicom` does not support store and now fails it too.
- (AURA-2257) `dicom_scu_streaming` now follows the `Command`. Before, it ignored it. A request from a FHIR or DICOMweb endpoint that maps to `Query` runs C-FIND and one that maps to `Store` runs C-STORE. Both ran C-GET before. A `Command` with no supported DIMSE service, such as `delete` or `ping`, is rejected.
- Breaking: Harmony now logs at `logging.log_level`, which defaults to `error`. Before, stdout always logged at INFO. With no `RUST_LOG` and no `log_level`, Harmony now prints only errors, so the `Starting Harmony` line and other INFO lines no longer appear. Set `log_level = "info"` or `RUST_LOG=info` to get them back. `RUST_LOG` overrides `log_level`. A `RUST_LOG` value that does not parse is ignored with a warning on stderr. A `log_level` other than trace, debug, info, warn or error stops startup, also for a `Config` built in code.

### Fixed
- (AURA-2398) A `dicom_scu` C-GET for a study the PACS does not hold now answers HTTP 404 with `{"error": "Study not found"}`, as C-MOVE does. Before, it answered 200 with `file_count: 0`, and a `jmix` pipeline then failed with a 500 when it tried to package the empty folder. A C-GET that receives no instance and ends with a warning status, or whose instances were all refused, now fails instead of reporting success.
- (AURA-2398) `jmix_builder` answers 502 when a retrieve reports success but delivers no files. Before, the jmix-rs build error became a 500.
- Security: Breaking: a request or target path with `..%2f`, `..%5c`, `..;/`, a double-encoded form such as `%252e%252e`, `..%00`, or an overlong UTF-8 or `%u` dot now gets the same rejection as `..`: 400 at the entry point, and a failed request at the backend. Before, Harmony passed these through because its own HTTP client does not resolve them. An upstream that decodes `%2f` first, or strips `;` path parameters as Tomcat does, resolved them, so a client could leave the backend's base path with the target credential or pass a `path_filter` allow rule. A path that takes more than three levels of decoding, holds a `%u` escape, or decodes to invalid UTF-8 is also rejected, so a path in a legacy encoding such as Latin-1 (`%e9`) now fails. See docs/configuration/backends.md.
- Security: `http`, `http3`, `fhir`, `jmix_backend` and `http_streaming_backend` backends now reject a path with a `.` or `..` segment, plain or percent-encoded, before they send it. Before, only the path the client sent was checked, so a `transform` or `metadata_transform` that copied a client value into `target_details.uri` could leave the backend's `base_url` path with the target credential. The request now fails, and the client gets 502. A query string is not checked. See docs/configuration/middleware-transforms.md.
- Security: a target `uri` with no leading `/` can no longer change the host. Before, `full_url` joined it directly to `base_url`, so `@evil.com/x` from a transform sent the request and the target credential to `evil.com`. Harmony now adds the `/`. This also changes `https://host/fhir` plus `Patient`, which now gives `/fhir/Patient` and not `/fhirPatient`.
- Security: the `dimse_to_jmix` upload now follows only a 307 or 308 to the same origin. Before, a 307 or 308 resent the study ZIP to any origin, also from https to http in clear text. Any redirect sent custom headers to the new origin. A 301, 302 or 303 dropped the ZIP, and a 200 on the redirect target then logged the upload as done with nothing stored. Any other redirect now fails the upload, so an upstream that moves its upload URL must be reconfigured. See docs/configuration/backends.md.
- (AURA-2584) Security: a client can no longer send a second value for a backend's `api_key` header. Before, `http`, `fhir` and `jmix_backend` backends added the target's credential and then appended the client's headers, so a client's own `X-API-Key` reached the upstream beside Harmony's. An upstream that read the last value accepted the client's key. The credential now replaces any header of the same name, in any letter case. It also replaces a name that differs only by `_` for `-`, because CGI-style upstreams read them as one header. See docs/configuration/backends.md.
- (AURA-2584) Breaking for mesh egress: a backend with `bearer` or `basic` `authentication` and a mesh egress JWT now sends only the backend's credential. An `api_key` backend still sends both its key and the mesh JWT. Before, `http`, `fhir` and `jmix_backend` backends sent both as two `Authorization` headers, while HTTP/3 already sent only the backend's. An upstream that relies on the mesh JWT behind a backend with `bearer` or `basic` authentication will start rejecting those requests. Remove `authentication` from that backend to send the mesh JWT.
- (AURA-2584) `http_streaming_backend` now sends the backend's `authentication`. Before, it ignored the setting. It sent no credential and forwarded a client's `X-API-Key` alone, and with `forward_authorization = true` it also dropped the client's `Authorization`.
- (AURA-2584) Security: Breaking: a request path with a `.` or `..` segment, plain or percent-encoded, now gets 400 on HTTP and HTTP/3. Before, routing and `path_filter` saw the path unresolved and the HTTP client resolved it. A client could leave the backend's `base_url` path with Harmony's credential, or pass a `path_filter` allow rule. `dicom_to_dicomweb` now rejects a C-GET or C-MOVE identifier whose UID is not dot-separated digit groups, because it puts the UID in the backend path. See docs/configuration/backends.md.
- (AURA-2584) Security: a backend with `authentication` no longer follows a redirect to another origin. Before, an `api_key` header went to the redirect target. The 3xx response now goes back to the client, and `http_streaming_backend` fails the request. The `webhook` middleware follows the same rule. No backend now follows a redirect from https to http, with or without `authentication`. See docs/configuration/backends.md.
- (AURA-2584) Security: a client can no longer use its `Connection` header to remove a header Harmony set, such as the mesh JWT or a middleware identity header. Only headers the client sent are removed this way.
- Security: a `storage` backend write no longer lets a request value choose a path outside its place in `write_pattern`. A placeholder value that is empty, is `.` or `..`, or holds `/` or `\` now fails the write. So does a placeholder with no value. Before, a value such as `PatientID = "a/b"` added folders, and an unresolved placeholder stayed in the path as text, so every such request overwrote one file. Each placeholder is now filled once, and a value is not scanned for further placeholders. `{uuid}` and `{timestamp}` are always generated. Before, a request value named `uuid` replaced the random name, so a client could overwrite a chosen file. `read_pattern` is unchanged. See docs/configuration/backends.md.
- DIMSE requests received by a `dicom_scp` endpoint now carry the SCU's address in `remote_addr` and its port in `remote_port`. Before, the DIMSE adapter recorded no address. A policy with an `ip_allow` rule denied every C-FIND, C-GET, C-MOVE and C-STORE, an `ip_deny` rule never matched, and per-IP rate limits put all DIMSE traffic in one `unknown` bucket. An `ip_deny` rule on a `dicom_scp` pipeline now denies the addresses it lists. Rate limits on DIMSE are now per client IP. Before, the shared bucket acted as a single global limit, so DIMSE limits are now looser in practice. See docs/configuration/policies-middleware.md.
- A `dicom_scp` endpoint now removes its copy of a received C-STORE instance after the store. The copy is written to `<storage>/dimse/` (or `./tmp/dimse/` with no storage backend) before the pipeline runs. Before, nothing deleted it: not on success, not on a failure, and not when the `policies` middleware denied the client. A denied client could fill the disk and leave unvetted PHI on it. The copy is now removed on a denial, on any failure, and on a successful store through a pipeline with a backend. A successful store through a pipeline with no backend keeps the copy, because that copy is the stored instance. Put `policies` before `dimse_to_jmix`, because a later denial cannot undo staging. See docs/configuration/policies-middleware.md.
- (AURA-2417) HTTP/3 requests now carry the client address in `remote_addr`, taken from the QUIC peer address. Before, the HTTP/3 listener recorded no address. A policy with an `ip_allow` rule denied every HTTP/3 request with 403, and per-IP rate limits had no key for HTTP/3 traffic. QUIC connection migration is now off on HTTP/3 listeners. With it on, a client could make the listener use a new, unchecked source address for a request and get past an `ip_allow` rule. A client whose IP changes, for example after a NAT rebind or a switch from Wi-Fi to mobile data, now loses its connection and must reconnect. Rate limits on HTTP/3 are now per client IP. Before, all HTTP/3 traffic shared one `unknown` bucket, which acted as a single global limit, so HTTP/3 limits are now looser in practice. See docs/configuration/policies-middleware.md.
- IP rules and rate limits in the policies middleware now treat an IPv4-mapped IPv6 client address (`::ffff:a.b.c.d`) as the IPv4 address it carries. A dual-stack listener (`bind_address = "::"` with `IPV6_V6ONLY=0`, the default on Linux and macOS) reports IPv4 clients this way. Before, an IPv4 `ip_allow` CIDR denied those clients with 403, an IPv4 `ip_deny` CIDR did not block them, and a client counted against two rate-limit buckets, one per form. Rules written as IPv6 networks such as `::ffff:10.0.0.0/104` still match. See docs/configuration/policies-middleware.md.
- Security: a failed request to an `http`, `jmix` or `http_streaming` backend no longer puts the full URL in the error. The error is logged at ERROR, the default level. The URL carried query values such as patient names, or a path holding a patient ID. Harmony now removes the URL from the send error, the body read error and the stream error. The `http`, `jmix` and `http3` debug lines, HTTP/3 included, now log the URL without its query string. The `http_streaming` backend logs its target URL at DEBUG instead of INFO, without the request path.
- Security: logs no longer contain patient data from `dimse_to_jmix`, the `http_streaming` backend or the `http` backend. `dimse_to_jmix` logged the Study Instance UID at ERROR when the upload or flush failed, at WARN when staging cleanup failed, and at DEBUG. It now logs the JMIX package id. `http_streaming` logged upstream SSE `error` data and JSON `_error` values at WARN. It now logs only their size or JSON type. Its DEBUG target line now shows the base URL and `path_prefix` without the request path, which can hold a patient ID. The `http` backend logged a non-HTTP request URI, such as `dimse://...`, at DEBUG. It now logs only the scheme.
- Security: a failed request to a `fhir` backend no longer puts the full URL in the error. The error is logged at ERROR, the default level, and the URL carried FHIR search values such as `name` and `birthdate`. reqwest adds the URL to its error text, and Harmony now removes it from both the send error and the body read error.
- Security: debug logs no longer contain patient data or credentials from `dicom_flatten`, `metadata_transform`, `mock_dicom`, `dicom_scu_streaming`, `dicom_to_http` and the `fhir` backend. They logged the full DICOM JSON, request headers including `Authorization`, cookies, C-FIND query values, or FHIR URLs with search parameters. They now log only top-level keys and size, header names, query tag numbers, or the URL without its query string. The `transform` middleware still logs full payloads when its `debug` option is `true`.
- Config reload now warns when `[logging]`, `[storage]` or another table read at startup changes. Before, it reported those changes as applied. The watcher logs `Changes to [...] are only partly applied; restart the process for full effect` at WARN level. `ConfigDiff` has a new `process_restart_required` field.
- The logger now honours `RUST_LOG` and `logging.log_level`. Before, stdout ignored both and logged at INFO, and with `log_to_file = true` there was no filter at all, so stdout and the log file got every level including TRACE.
- (AURA-2426) A backend response with a non-JSON text body now reaches the client. Before, `text/html`, `text/plain`, `application/xml` and other non-JSON, non-binary bodies came back with the right status and `Content-Type` but an empty body, because the response conversion dropped them. The body now passes through unchanged. So do bytes that are not valid UTF-8, and a body with a JSON `Content-Type` that does not parse as JSON, such as an HTML error page. Media types are now matched without regard to case. Response middleware such as `transform` still works on JSON only, so a response `transform` does not redact a text body. See docs/configuration/middleware.md.
- (AURA-2426) A `dicom_scp` endpoint in front of an HTTP backend now fails a C-FIND or C-GET when the backend answers 200 with a body that is not JSON, such as a login page. Before, the empty body made it answer with no matches. The `dicom_to_dicomweb` middleware now maps a non-JSON QIDO-RS response to status `0xC000` and no longer reports it as one match.
- (AURA-2476) A C-STORE received by a `dicom_scp` endpoint now reaches the PACS behind a `dicom_scu` backend, also when the backend uses the legacy service name `dicom`. Before, the backend got a JSON body without the instance, read that JSON as a DICOM data set and failed with a parsing error, so no instance was ever forwarded on this pipeline shape. The endpoint now puts the instance in the body as base64 in `part10_b64`, as it already did for `dicom_scu_streaming`, and the backend sends it. `dicom_scu` rejects a JSON store body without `part10_b64`, rejects a body that starts with `{` and is not valid JSON, and never opens the path in its `file` key. A Part 10 body, a bare data set body and DICOMweb STOW-RS are unchanged. An instance with compressed pixel data still cannot be sent (AURA-2470). See docs/configuration/backends.md.
- (AURA-2467) A C-STORE bridged to another Harmony is no longer acknowledged as stored when the receiving Harmony could not store it. Before, a `dicom_scp` endpoint in front of `dicom_to_http` and `http_streaming_backend` answered the sending device with status `0x0000` even when the receiver's PACS was down or refused the instance, so the device could delete an image that was stored nowhere. The receiver reports the failure as `"success": false` in its response line under HTTP 200, and the sender did not read it. The `dicom_scp` endpoint now fails the store with status `0xC000` when the response body has `"success": false`. Only the sending Harmony needs the upgrade. See docs/architecture/dicom-streaming.md.
- (AURA-2408) Security: `dicom_scu_streaming` no longer opens a file that a C-STORE request names. Before, a JSON body with a `file` key made the backend read that path with the proxy's own rights, so any client that could reach the endpoint could make it read files on the host. The request must now carry the instance as a DICOM Part 10 file, either as the body or as base64 in the `part10_b64` key of a JSON body. A body with `file` and no `part10_b64` is rejected. So is a body that is not a Part 10 file, which the backend used to parse as Implicit VR Little Endian.
- (AURA-2408) A C-STORE bridged to another Harmony with `dicom_to_http` and `http_streaming_backend` no longer depends on both sharing a disk. The request body is the Part 10 file with `Content-Type: application/dicom`, and the `x-dicom-transfer-syntax`, `x-dicom-sop-class-uid` and `x-dicom-sop-instance-uid` headers describe it. The receiving backend rejects a request in which one of those headers disagrees with the file. Before, the body was JSON with a path on the sending host. See docs/architecture/dicom-streaming.md.
- (AURA-2391) Final C-GET and C-MOVE responses no longer carry the Number of Remaining Sub-operations attribute, which PS3.4 forbids outside Pending responses.
- (AURA-2433, AURA-2411, AURA-2427) HTTP-based backends no longer forward the client's `Authorization` header upstream by default. Pass-through proxies must now set `forward_authorization = true`. The upstream no longer receives two `Authorization` headers when the backend or mesh egress sets its own.
- (AURA-2427) `http_streaming_backend` no longer forwards `Host` and hop-by-hop headers. All HTTP-based backends now also strip headers named in the client's `Connection` header, plus `TE`, `Trailer`, `Proxy-Authorization` and `Proxy-Authenticate`.
- (AURA-2460) `transform` and `metadata_transform` no longer pass `"command": null` to the JOLT spec when the request has no `Command`. The key is left out. Before, a spec that copied its whole input with `"*": "&"` and then used `default` to supply `command` did nothing, because `default` treats a null as present. A spec that tests for a null `command` now sees a missing key.
- (AURA-2438) An `ip_allow` rule in the policies middleware is now a required gate. Before, any other allow rule (for example a `method` rule in allow mode) admitted clients from outside the allowlist. A client IP that matches no `ip_allow` rule in any of the middleware's policies now gets 403. `ip_allow` rules form a union, within a policy and across policies. When an allowlist exists, a request with an unknown client IP is also denied. See docs/configuration/policies-middleware.md.
- (AURA-2440) `http`, `http_streaming` and `echo` endpoints now route GET, HEAD, POST, PUT, PATCH, DELETE and OPTIONS to the pipeline. Before, PATCH and OPTIONS (and PUT and DELETE on `echo`) got 405 from the router, so policies and backends never saw them. The `http` backend now forwards OPTIONS. TRACE and CONNECT are still not routed.
- (AURA-2443) HTTP endpoints whose paths overlap on one network, such as `/v1/checkout/sessions` and `/v1/checkout/sessions/{id}/complete`, no longer make Harmony panic at startup. Each request goes to the endpoint whose path matches most specifically (see docs/architecture/router.md). If that endpoint does not allow the method, the answer is 405 with an `Allow` header; the request never falls through to a less specific endpoint. Two endpoints with routes of the same shape, whatever their methods, including one endpoint listed in two pipelines on the same network, and invalid route paths now fail config load with an error naming both endpoints and their files. Before, the router dropped one of the pipelines at random.

## [0.12.3] - 2026-01-30

### Fixed
- DICOM C-GET ordering bug that could return results in incorrect order

## [0.12.2] - 2026-01-21

### Fixed
- PDU Size negotiation in SCU

## [0.12.1] - 2026-01-21

### Added
- Release profile optimization with LTO (Link Time Optimization) and single codegen unit for improved runtime performance

### Fixed
- PDU size negotiation in DIMSE SCP association and response handling
- Incorrect crate version dependencies in Cargo.lock

## [0.12.0] - 2026-01-08

### Highlights
- Data mesh architecture with provider resolution and mesh authentication
- HTTPS/TLS support for secure connections
- Enhanced DICOM capabilities with C-STORE on SCU and improved protocol handling
- Version flag support for CLI
- Improved configuration management and cloud integration
- HTTP/3 (QUIC) support for both inbound listeners and outbound backends
- New middleware for DICOM to DICOMweb protocol translation
- Enhanced webhook middleware for event integration and audit logging
- Improved middleware type validation

### Added
- (AURA-2241) Data mesh infrastructure
  - Basic mesh data architecture and routing
  - Mesh authentication and token management
  - Route mesh ingress routes to matching endpoints
  - Provider resolution for mesh participants
  - Support for ingress/egress configuration in meshes
- (AURA-2240) HTTPS/TLS support for secure connections
- (AURA-2248) C-STORE support on DICOM SCU for sending datasets
- (AURA-2245) Provider resolution system
- CLI version flag (`--version` or `-v`) to display harmony version
- Configuration push on startup option for cloud integration
- Support for `id` field on proxy and services configuration
- Enhanced startup error messages for better diagnostics
- DICOM flatten support for left-side middleware
- C-STORE dataset available in envelope for middleware processing
- Basic DICOM keys added to DIMSE crate
- Build command for creating release binaries for testing
- HTTP/3 (QUIC) protocol support
  - HTTP/3 inbound listeners with TLS configuration
  - HTTP/3 backend connectivity for outbound requests
  - Coexistence with HTTP/1.x and HTTP/2 on same network
- DICOM to DICOMweb middleware for protocol translation
  - Enables DICOM SCP endpoints to proxy to DICOMweb-compatible backends
- Webhook middleware for event integration
  - Integration with external event systems

### Changed
- Migrated `backend_path` to services configuration
- Token handling now saves tokens when provided via environment variables
- Management service organization improved
- Made JWT `_alg` field optional for flexibility
- Improved middleware type validation

### Fixed
- Process no longer exits on invalid config reload (gracefully handles errors)
- Race conditions in DICOM port allocations resolved
- Base64 decoding issues on DICOMweb responses corrected
- DICOM to DICOMweb STOW functionality fixed
- PDU size support added for DICOM associations
- Various DICOM protocol-level fixes for improved stability
- Race conditions between cloud polling and force updates prevented
- Config writer bug fixed
- Safer handling for ingress/egress names in meshes
- Missing ingress/egress on mesh no longer causes fatal errors
- runbeam-sdk dependency issues resolved
- Test resource conflicts (dcmqrscp) resolved
- DICOMweb test stability improved
- Dev install script fixed
- Fixed validation failures for `jwt_auth` middleware
- Missing targets no longer cause crashes during configuration validation

### Documentation
- Provider and mesh documentation updates

### Dependencies
- Internal crates updated to 0.12.0 (dimse, dicom_json_tool, harmony_transform, harmony-database, harmony-filesystem)

## [0.10.1] - 2025-12-14

### Fixed
- Target details are now constructed correctly in the pipeline executor, fixing issues with target configuration propagation

## [0.10.0] - 2025-12-11

### Added
- Debug logging support for JOLT transforms (enable with `debug = true` in transform middleware config)
- Environment variable validation: `proxy.required_env_vars` field enforces required environment variables at startup with clear error messages
- Sensitive field patterns: `proxy.sensitive_field_patterns` field for log redaction rules
- JWT authentication: Support for deprecated `leeway_seconds` field as fallback to `leeway_secs` for backward compatibility

### Changed
- Transform pipeline behavior improved for better handling of nested array structures
- Query parameter handling improved to preserve parameters set by middleware
- Target details now available earlier in the request processing pipeline

### Fixed
- Transform arrays now handled correctly (via harmony-jolt 0.7)
- Query parameters are now properly cleared if provided by middleware
- Target details can now be set in transforms without requiring pre-existing entry
- Test suite improvements and stability fixes

### Dependencies
- Updated harmony-jolt to 0.7.0 for improved array transformation handling

## [0.9.0] - 2025-12-07

### Highlights
- Enhanced debugging and data transformation capabilities with new middleware
- Improved DICOM handling with structure flattening/unflattening
- Extended DIMSE SCP service with C-STORE support
- Configuration flexibility with environment variable replacement
- Refactored and streamlined DIMSE implementation

### Added
- (AURA-2226) Data dumper middleware for inspecting and debugging pipeline data
- New `dicom_flatten` and `dicom_unflatten` middleware for flattening DICOM structures in pipelines
- Additional `left` / `right` transform application options in middleware configuration
- Filesystem/S3 backend type
- Support C-STORE on the DIMSE SCP service
- Support for environment variable replacement in configuration files

### Changed
- Transform pipeline now uses a more consistent internal data structure for normalized/transform data
- DIMSE crates (SCU/SCP) refactored to reduce reliance on dcmtk and improve maintainability
- Demo scripts updated to reflect current examples and configuration
- Minor internal cleanups

### Fixed
- Transform behavior and FHIR DICOM example pipeline reliability improvements
- FHIR and FHIR-DICOM example authentication and configuration issues
- DIMSE task handling and related example correctness
- Doctest stability and test-only file handling
- Improved configuration error handling
- Config reload blocking on first run

### Documentation
- General docs improvements and pass over existing content
- Chore-level documentation updates and AI assistant rules refinements

### Dependencies

## [0.8.0] - 2025-11-24

### Highlights
- Major authentication and authorization overhaul with new authentication handling system
- Normalized connection configuration support for all endpoint and backend types
- Updated to runbeam-sdk 0.9 for improved cloud integration
- Enhanced peer and target configuration with connection references

### Breaking Changes
- Authentication system has been redesigned - old auth configurations need to be migrated to the new authentication handling system
- Backend and target configurations now support authorization settings that may require config updates

### Added
- (AURA-2196) New authorization support for backends and targets
  - Fine-grained authorization controls at the backend level
  - Target-specific authorization configuration
  - Integration with new authentication handling system
- (AURA-2196) Redesigned authentication handling system
  - More flexible and extensible authentication framework
  - Improved JWT token validation
  - Better separation of authentication and authorization concerns
- (AURA-2205) Normalized ConnectionConfig support for all services
  - `fhir`, `dicomweb`, `jmix`, and `echo` endpoints now support connection settings
  - Backend services respect connection configuration including `base_path` and protocol-derived URLs
  - Configuration references via `target_ref` and `peer_ref` for cleaner configuration
- (AURA-1973, AURA-2127) Basic peer and target configuration
  - Foundation for peer-to-peer communication patterns
  - Target configuration for more flexible routing

### Changed
- Replaced existing authentication system with new authentication handling framework
- Enhanced configuration validation for connection settings
- Improved error messages for authentication and authorization failures

### Fixed
- JWT token validation error that could cause authentication failures
- Connection configuration handling for various service types

### Dependencies
- Updated runbeam-sdk to 0.9.0 (from 0.7.x)
- SDK update to 0.8 as intermediate step

## [0.7.1] - 2025-11-20

### Highlights
- Enhanced deployment options with Helm charts and Docker Compose
- Improved security and deployment best practices
- Better documentation for cloud deployment scenarios

### Added
- Helm chart for Kubernetes deployment with security best practices
- Docker Compose quickstart for simple installation
- Cloud Run deployment documentation
- Pre-built Docker images for easier deployment

### Changed
- Updated Docker base image to debian:stable-slim for improved security
- Removed version pinning from docker-compose for flexibility
- Improved Helm chart security (container UID collision prevention, non-root user)

### Fixed
- Container UID collision prevention in Helm charts
- Security hardening in Helm deployment configuration

## [0.7.0] - 2025-11-19

### Highlights
- Updated runbeam-sdk integration to 0.7.x for improved cloud connectivity
- Removed OpenSSL dependencies from build pipeline for better portability
- Enhanced configuration handling for Runbeam authorization and API defaults
- Docker build improvements and testing infrastructure

### Changed
- Updated runbeam-sdk dependency to 0.7.x
- Improved config handling for cloud integration
- Enhanced Docker build workflow with better testability
- Standardized internal crate versions to 0.7.0 across workspace

### Fixed
- Runbeam authorization and config sync issues
- Default API URL configuration in cloud integration
- OpenSSL dependencies removed from build pipeline for improved cross-platform support
- Docker build dependencies (libdus) for production images
- Test stability and reliability improvements

### Dependencies
- Updated runbeam-sdk to 0.7.x
- Internal workspace crates (harmony-database, harmony-filesystem) bumped to 0.7.0

## [0.6.0] - 2025-11-17

### Highlights
- Binary name standardized to `harmony` for a consistent CLI and deployment experience
- New policy-based middleware for fine-grained request handling and authorization
- Additional data type handling in core pipeline processing (AURA-2195)
- New smoketest example to validate end‑to‑end configuration quickly

### Breaking Changes
- Binary name is now `harmony` (previously some docs referred to `harmony-proxy`); update any custom scripts or automation accordingly

### Added
- Policy-based middleware with new policy types and examples
- Additional content/data type support in the pipeline (AURA-2195)
- New `smoketest` example configuration to exercise key paths
- Internal crate versions bumped to 0.6.0 (`dimse`, `dicom_json_tool`, `harmony_transform`) for consistency with the main `harmony` crate

### Changed
- Standardized documentation examples to use the `harmony` binary name
- Clarified install and Docker usage instructions around the `harmony` binary
- Updated examples to reflect current policy and pipeline behavior
- Renamed release build workflow for clearer CI semantics

### Fixed
- Hot reload now correctly watches and applies updates to pipelines
- Fixed config watching failures for pipeline updates
- Query/path parameter handling no longer strips parameters from paths
- Hop-by-hop headers are no longer proxied to backends
- Policy configuration and return types aligned with the new middleware
- Minor path and build warnings, plus various test and example fixes

### Documentation
- Updated README and docs to reference `harmony` as the primary binary name
- Added/expanded policy and installation documentation

### Dependencies
- Internal crates updated to version 0.6.0 (no external dependency version changes)
- runbeam-sdk dependency refreshed to the latest compatible 0.6.x

## [0.5.0] - 2025-11-10

### Highlights
- Hot configuration reload with zero-downtime updates for routes/middleware/backends
- Runbeam Cloud integration for gateway authentication and authorization
- Production-ready DICOM SCP implementation with full C-ECHO, C-FIND, C-GET, C-MOVE support
- Enhanced security with encryption key management and token storage
- Migration from fulvio-jolt to jolt-rs for transform middleware

### Breaking Changes
- Transform middleware now requires jolt-rs instead of fluvio-jolt
- JOLT specification format remains compatible but dependency has changed

### Added
- (AURA-2175) Hot-swappable configuration with file watcher and zero-downtime reloads
  - Automatic config reload on file changes (200ms debounce)
  - Zero-downtime updates for middleware, routes, backends, logging, and storage config
  - Selective adapter restart for network topology changes
  - Config validation before applying changes with automatic rollback on errors
- (AURA-2064) Runbeam Cloud authentication and authorization integration
  - JWT-based gateway authorization via Management API `/authorize` endpoint
  - Machine token lifecycle management with 30-day expiry
  - Secure token storage with OS keyring support (macOS Keychain, Linux Secret Service, Windows Credential Manager)
  - Encrypted filesystem storage fallback using age X25519 encryption
  - Cloud polling for configuration and control plane synchronization
- (AURA-2073) Production-ready DICOM SCP implementation
  - Complete C-ECHO support for connectivity testing
  - C-FIND query operations with patient/study/series/image levels
  - C-MOVE dataset transfer requests
  - C-GET direct dataset retrieval
  - Configurable AE titles and service endpoints
  - Automatic persistent SCP orchestration for backend operations
- (AURA-2156) Integration with runbeam-sdk for unified API access
  - Replaced custom Runbeam API implementation with SDK
  - Unified storage abstractions for tokens and credentials
  - Better error handling and retry logic
- Security and encryption key management
  - Environment variable support for RUNBEAM_ENCRYPTION_KEY and RUNBEAM_JWT_SECRET
  - Multiple key management strategies (CLI-managed, environment variables, auto-generated)
  - Comprehensive encryption key documentation and best practices
  - Production deployment examples for Docker, Kubernetes, AWS ECS
- Network-aware unified startup and configuration
  - Adapter registry for managing protocol adapters lifecycle
  - Network-specific adapter spawning based on pipeline requirements
  - Improved startup logging and diagnostics
- Enhanced integration testing infrastructure
  - Easier test execution with improved test organization
  - Config reload integration tests
  - Cloud poller integration tests
  - Adapter registry lifecycle tests

- Auto-generated management network configuration
  - Management network automatically created if enabled but not explicitly configured
  - Simplifies setup for management API functionality
- Enhanced cloud polling with transform auto-download
  - Automatic download of referenced transform specifications before applying cloud configs
  - Improved error handling and validation during config sync
- Path filter middleware TOML serialization fixes

### Changed
- Replaced fulvio-jolt dependency with jolt-rs for transform middleware
  - Maintains compatibility with existing JOLT specifications
  - Improved performance and reliability
- Updated runbeam-sdk integration to latest version
  - Removed custom Runbeam API implementations
  - Simplified token management code
- Reorganized helper functions and test utilities
- Improved adapter spawning and lifecycle management

### Fixed
- SCP service initialization and lifecycle bugs
- Services no longer start if no endpoints are defined (prevents resource waste)
- C-ECHO and C-FIND test validation in DICOM SCP examples
- Workflow issues causing basic Rust test failures
- Various test stability improvements

### Documentation
- Added comprehensive encryption key management guide (docs/encryption-key-management.md)
- Enhanced security documentation with environment variables and deployment examples (docs/security.md)
- Added hot config reload architecture documentation (docs/config-reload.md)
- Updated transform middleware documentation for harmony-jolt migration

### Dependencies
- Added harmony-jolt 0.5.0 (replacing fluvio-jolt)
- Updated runbeam-sdk integration
- Added notify 6.1 for file watching
- Added arc-swap 1.7 for atomic config swapping

### Notes
- BREAKING: Transform middleware requires harmony-jolt dependency update
- Hot reload feature is production-ready as of this release
- DICOM SCP implementation is now feature-complete for Phase 1 requirements
- Runbeam Cloud integration requires environment variable configuration (RUNBEAM_JWT_SECRET)

## [0.4.0] - 2025-10-24

### Added
- FHIR backend support (AURA-2102)
- DICOMweb pagination, offset, filters, and date range queries (AURA-2087, AURA-2088)
- Config validation for TOML files
- End-to-end testing scripts

### Fixed
- JMIX builder wrong response with wrong header
- Incorrect slashes in paths
- mock_dicom backend patient level queries
- Transforms loading from non-app-root
- Missing middleware in validation
- Examples and test configurations

### Changed
- Refactored adaptor spawning logic

## [0.3.2] - 2025-10-22

### Added
- (AURA-2086) FHIR to DICOM pipeline support
- Unified CI/CD workflows for builds and releases
- Helm chart for Kubernetes deployment

### Changed
- Updated metadata transform functionality
- Unified Docker build workflows
- DockerHub repository naming

### Fixed
- FHIR to DICOM conversion
- Windows build shasum dependency
- OpenSSL dependency handling in builds
- Docker image tagging for releases

## [0.3.1] - 2025-10-21

### Added
- Improved ability to set TargetDetails in middleware
- (AURA-2103) HTTP backend with tests and related fixes
- (AURA-2113) Docker build support

### Fixed
- DIMSE op selection in DICOM backend
- Correctly extract manifest from zip if not available
- Echo endpoint functionality and added extra tracing
- Moved dimse_retrieve_mode to DICOM backend configuration
- Moved jmix options to the jmix_builder

## [0.3.0] - 2025-10-19

### Highlights
- Complete protocol adapter redesign built around the Router/Pipeline architecture for clearer request flow and easier extensibility. See docs/router.md and docs/adapters.md.
- Enhanced DIMSE support with more robust association handling and improved behavior for common operations.
- Configurable DICOM backends via a new backend abstraction, allowing you to select and configure different DICOM providers.
- Examples reorganized to match the new adapter/backends layout and to simplify getting started.
- Automatic persistent SCP orchestration for DICOM backend operations.
- Numerous bug fixes and dependency updates.

### Breaking Changes
- Protocol adapter interfaces were redesigned.
- Configuration format related to protocol adapters/backends has changed.

### Added
- Protocol-agnostic core module layout with HTTP and DIMSE adapters
- Backend abstraction for DICOM enabling configurable providers
- Automatic persistent DICOM SCP spawning for backend operations
- Configurable GET/MOVE operations for DICOM backends
- ServiceType protocol-agnostic response hooks
- Comprehensive tests for Phase 1 components

### Changed
- Router and pipeline integration updated to align with the new adapter design
- Examples directory layout updated with focused example directories
- DIMSE response conversion and status mapping improvements
- Deprecated dispatcher in favor of HttpAdapter delegation
- Management API fixes and improvements

### Fixed
- Backend skipping logic and associated tests
- State issues with JMIX package construction
- Management API functionality
- Transform test references updated to new example paths
- Multiple stability and correctness fixes across adapters, routing, and configuration validation

### Dependencies
- Updated jmix-rs to 0.3.2
- Upgraded core web stack and ecosystem crates

## [0.2.0] - 2025-10-17

### Added
- Management HTTP API with dedicated routes path and network separation (AURA-2097)
- DICOMweb basic implementation, including QIDO and WADO (AURA-1963). Not yet feature complete.
- Path filter middleware (AURA-2100)
- Metadata transform (AURA-2101)
- Mock DICOM backend to test DICOMweb middleware and endpoint
- JWT test coverage

### Changed
- DICOM/DICOMweb architectural improvements and service/middleware adjustments
- Test suite reorganization

### Fixed
- Middleware registration and execution (AURA-2098)
- More robust handling of middleware error types
- jmix and jmix-rs dependency issues
- dicomweb_bridge: pass includefield as return keys to findscu (restores missing attributes)
- Various test fixes and stability improvements

### Documentation
- DICOMweb testing guide

### Dependencies
- Bumped tracing-subscriber
- Dependabot cargo updates

### Notes
- No breaking changes since 0.1.1.

[0.12.3]: https://github.com/aurabx/harmony/compare/0.12.2...0.12.3
[0.12.2]: https://github.com/aurabx/harmony/compare/0.12.1...0.12.2
[0.12.1]: https://github.com/aurabx/harmony/compare/0.12.0...0.12.1
[0.12.0]: https://github.com/aurabx/harmony/compare/0.10.1...0.12.0
[0.10.1]: https://github.com/aurabx/harmony/compare/0.10.0...0.10.1
[0.10.0]: https://github.com/aurabx/harmony/compare/0.9.0...0.10.0
[0.9.0]: https://github.com/aurabx/harmony/compare/0.8.0...0.9.0
[0.8.0]: https://github.com/aurabx/harmony/compare/0.7.1...0.8.0
[0.7.1]: https://github.com/aurabx/harmony/compare/0.7.0...0.7.1
[0.7.0]: https://github.com/aurabx/harmony/compare/0.6.0...0.7.0
[0.6.0]: https://github.com/aurabx/harmony/compare/0.5.0...0.6.0
[0.5.0]: https://github.com/aurabx/harmony/compare/0.4.0...0.5.0
[0.4.0]: https://github.com/aurabx/harmony/compare/0.3.4...0.4.0
[0.3.2]: https://github.com/aurabx/harmony/compare/0.3.1...0.3.2
[0.3.1]: https://github.com/aurabx/harmony/compare/0.3.0...0.3.1
[0.3.0]: https://github.com/aurabx/harmony/compare/0.2.0...0.3.0
[0.2.0]: https://github.com/aurabx/harmony/compare/0.1.1...0.2.0

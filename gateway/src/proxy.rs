/// Reverse proxy to the LLM backend engine.
/// Forwards all /v1/* requests to the vllm-mlx backend,
/// supporting both regular JSON responses and SSE streaming.
///
/// Enhanced with Smart Router: inspects the `model` field to decide
/// whether to forward locally or to an external provider (OpenRouter, Gemini, OpenAI).

use axum::{
    body::Body,
    extract::State,
    http::{HeaderMap, Method, StatusCode, Uri},
    response::{Html, Response},
    routing::{any, get},
    Router,
};
use bytes::Bytes;
use futures::StreamExt;

use crate::admission::{AdmitGuard, Admitted};
use crate::config::BackendKind;
use crate::router::{self, ResolvedRoute};
use crate::telemetry;
use crate::AppState;

/// Build an OpenAI-shaped overload error (429/503) for shed requests.
/// Retryable: carries `Retry-After` so well-behaved clients back off instead
/// of hammering a saturated backend.
fn overloaded_response(
    status: StatusCode,
    err_type: &str,
    message: &str,
    retry_after_s: u64,
) -> Response {
    let body = serde_json::json!({
        "error": {
            "message": message,
            "type": err_type,
            "code": err_type,
            "param": serde_json::Value::Null,
        }
    })
    .to_string();
    metrics::counter!("proxy_shed_total", "type" => err_type.to_string()).increment(1);
    Response::builder()
        .status(status)
        .header("content-type", "application/json")
        .header("retry-after", retry_after_s.to_string())
        .body(Body::from(body))
        .unwrap()
}

/// OpenAI-shaped 400 for a model the fixed-model backend does not serve.
fn model_not_found_response(model: &str, served: &str) -> Response {
    let body = serde_json::json!({
        "error": {
            "message": format!("Model '{model}' is not served. Available model: '{served}'."),
            "type": "invalid_request_error",
            "code": "model_not_found",
            "param": "model",
        }
    })
    .to_string();
    metrics::counter!("proxy_model_not_found_total").increment(1);
    Response::builder()
        .status(StatusCode::BAD_REQUEST)
        .header("content-type", "application/json")
        .body(Body::from(body))
        .unwrap()
}

/// Proxy handler — routes request based on model prefix, then forwards and streams response.
#[tracing::instrument(skip(state, headers, body), fields(method = %method, uri = %uri, model = tracing::field::Empty, caller = tracing::field::Empty, request_id = tracing::field::Empty))]
async fn proxy_handler(
    State(state): State<AppState>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Body,
) -> Result<Response, StatusCode> {
    let start = std::time::Instant::now();
    let path_owned = uri.path_and_query().map(|pq| pq.as_str().to_string()).unwrap_or_else(|| "/".to_string());
    let path = path_owned.as_str();

    // Collect request body
    let body_bytes = match axum::body::to_bytes(body, 10 * 1024 * 1024).await {
        Ok(b) => b,
        Err(e) => {
            tracing::error!("Failed to read request body: {}", e);
            return Err(StatusCode::BAD_REQUEST);
        }
    };

    // ── Route Resolution ────────────────────────────────────────────────
    // Only attempt routing for chat/completions endpoints
    let is_completion_path = path == "/chat/completions"
        || path == "/completions"
        || path == "/v1/chat/completions"
        || path == "/v1/completions";

    // Extract requested model
    let requested_model = if is_completion_path {
        serde_json::from_slice::<serde_json::Value>(&body_bytes)
            .ok()
            .and_then(|json| json.get("model").and_then(|m| m.as_str()).map(String::from))
    } else {
        None
    };

    if let Some(ref model) = requested_model {
        tracing::Span::current().record("model", model.as_str());
    }

    // Record caller attribution on the exported span so downstream consumers
    // (heimdall-trace / Laminar) can filter by originating service (e.g.
    // `caller=iris`) and join all spans of one pipeline run by `request_id`.
    if let Some(caller) = headers.get("x-asgard-caller").and_then(|v| v.to_str().ok()) {
        tracing::Span::current().record("caller", caller);
    }
    if let Some(req_id) = headers.get("x-request-id").and_then(|v| v.to_str().ok()) {
        tracing::Span::current().record("request_id", req_id);
    }

    // Extract tenant-specific provider key from header
    let provider_key = router::extract_provider_key(&headers);

    // Resolve route
    let route = if let Some(ref model) = requested_model {
        match router::resolve_route(model, &state.config, provider_key.as_deref()) {
            Ok(r) => r,
            Err((status, msg)) => {
                tracing::warn!("Route resolution failed: {}", msg);
                return Ok(Response::builder()
                    .status(status)
                    .header("content-type", "application/json")
                    .body(Body::from(
                        serde_json::json!({"error": {"message": msg}}).to_string(),
                    ))
                    .unwrap());
            }
        }
    } else {
        // Non-completion paths (e.g. /v1/models) → always local
        ResolvedRoute::Local {
            model: String::new(),
        }
    };

    match route {
        ResolvedRoute::Local { ref model } => {
            handle_local_proxy(state, method, uri, headers, body_bytes, path, model, start).await
        }
        ResolvedRoute::LocalVlm { ref model, port } => {
            handle_local_vlm_proxy(state, method, uri, headers, body_bytes, path, model, port, start).await
        }
        ResolvedRoute::External {
            ref provider,
            ref model,
            ref base_url,
            ref api_key,
        } => {
            handle_external_proxy(
                state,
                method,
                headers,
                body_bytes,
                path,
                provider,
                model,
                base_url,
                api_key,
                &requested_model.unwrap_or_default(),
                start,
            )
            .await
        }
    }
}

/// Forward request to the local MLX/llama.cpp backend (existing behavior).
async fn handle_local_proxy(
    state: AppState,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body_bytes: Bytes,
    path: &str,
    model: &str,
    start: std::time::Instant,
) -> Result<Response, StatusCode> {
    let target_base_url = state.config.backend_url();
    let backend_url = format!("{}{}", target_base_url, path);

    tracing::info!("{} {} → {} (local)", method, uri, backend_url);

    // Hot-swap logic: check if the request asks for a different MLX model
    let is_completion_path = path == "/chat/completions"
        || path == "/completions"
        || path == "/v1/chat/completions"
        || path == "/v1/completions";

    // A fixed-model backend never swaps: hotswap.sh would start mlx_lm.server
    // beside it and exhaust memory.
    if state.config.backend_kind == BackendKind::Inference {
        let served = state.config.llm_model.as_str();
        if is_completion_path && !model.is_empty() && model != served {
            tracing::warn!("Refusing model '{}': backend serves only '{}'", model, served);
            return Ok(model_not_found_response(model, served));
        }
    } else if is_completion_path && !model.is_empty() {
        let current_model = {
            let lock = state.active_model.read().unwrap();
            (*lock).clone()
        };

        if model != current_model && !model.is_empty() {
            tracing::info!(
                "🔄 Model swap requested: '{}' != '{}'",
                model,
                current_model
            );
            let _guard = state.swap_lock.lock().await;

            // Double-check inside lock
            let current_model = {
                let lock = state.active_model.read().unwrap();
                (*lock).clone()
            };

            if model != current_model {
                tracing::warn!("Executing hot-swap to {}...", model);
                let output = tokio::process::Command::new("./scripts/hotswap.sh")
                    .arg(model)
                    .current_dir(&state.config.project_dir)
                    .output()
                    .await;

                match output {
                    Ok(out) if out.status.success() => {
                        tracing::info!("✅ Hot-swap successful!");
                        let mut lock = state.active_model.write().unwrap();
                        *lock = model.to_string();
                    }
                    Ok(out) => {
                        let stderr = String::from_utf8_lossy(&out.stderr);
                        let stdout = String::from_utf8_lossy(&out.stdout);
                        tracing::error!(
                            "❌ Hot-swap script failed: {}\nStdout: {}",
                            stderr,
                            stdout
                        );
                        return Err(StatusCode::INTERNAL_SERVER_ERROR);
                    }
                    Err(e) => {
                        tracing::error!("❌ Failed to execute hot-swap script: {}", e);
                        return Err(StatusCode::INTERNAL_SERVER_ERROR);
                    }
                }
            }
        }
    }

    // Inject `chat_template_kwargs.enable_thinking: false` so thinking-mode
    // chat templates (Qwen3, Gemma3+ with a4b variants) emit the answer in
    // `message.content` instead of `message.reasoning`. Caller-supplied
    // `chat_template_kwargs.enable_thinking` always wins; non-JSON or
    // non-chat payloads pass through untouched.
    let body_bytes = if is_completion_path {
        let body_bytes = inject_disable_thinking_default(body_bytes);
        if state.config.backend_kind == BackendKind::Inference {
            inject_mlx_defaults(body_bytes)
        } else {
            body_bytes
        }
    } else {
        body_bytes
    };

    // ── Tier 1: bounded FIFO admission control ──────────────────────────
    // Gate only the generation endpoints (the batch-limited work). Cheap
    // passthrough paths like /v1/models are never queued. External providers
    // are gated by their own capacity, not here.
    let admit = if is_completion_path {
        match state.admission.admit().await {
            Admitted::Ok(guard) => Some(guard),
            Admitted::Full => {
                tracing::warn!("🚦 admission: queue full → 429 (depth={})", state.admission.depth());
                return Ok(overloaded_response(
                    StatusCode::TOO_MANY_REQUESTS,
                    "rate_limit_exceeded",
                    "Backend at capacity: too many concurrent requests queued. Retry shortly.",
                    2,
                ));
            }
            Admitted::Timeout => {
                tracing::warn!("🚦 admission: queue wait timed out → 503");
                return Ok(overloaded_response(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "server_overloaded",
                    "Backend busy: timed out waiting for a generation slot. Retry shortly.",
                    5,
                ));
            }
        }
    } else {
        None
    };

    // Forward to local backend
    forward_request(
        &state,
        method,
        uri,
        headers,
        body_bytes,
        &backend_url,
        None, // No auth override for local
        "local",
        model,
        start,
        admit,
    )
    .await
}

/// Inject `chat_template_kwargs.enable_thinking: false` into a JSON
/// chat-completion body if (and only if) the caller hasn't already set it.
///
/// Returns the original bytes unchanged when the body isn't parseable JSON,
/// isn't a JSON object, or already carries an explicit `enable_thinking`.
fn inject_disable_thinking_default(body_bytes: Bytes) -> Bytes {
    let Ok(mut json) = serde_json::from_slice::<serde_json::Value>(&body_bytes) else {
        return body_bytes;
    };
    let Some(obj) = json.as_object_mut() else {
        return body_bytes;
    };
    // Only act on chat-completion shape (must carry `messages`).
    if !obj.contains_key("messages") {
        return body_bytes;
    }

    let kwargs = obj
        .entry("chat_template_kwargs".to_string())
        .or_insert_with(|| serde_json::json!({}));
    let Some(kwargs_obj) = kwargs.as_object_mut() else {
        // Caller passed a non-object — leave their value alone.
        return serde_json::to_vec(&json).map(Bytes::from).unwrap_or(body_bytes);
    };
    if !kwargs_obj.contains_key("enable_thinking") {
        kwargs_obj.insert(
            "enable_thinking".to_string(),
            serde_json::Value::Bool(false),
        );
    }

    serde_json::to_vec(&json).map(Bytes::from).unwrap_or(body_bytes)
}

/// Fill the generation defaults `mlx_lm.server` applies when a caller leaves
/// them out, so callers get the same behaviour from the inference backend. Its
/// own defaults sample, and leave the answer length unbounded.
fn inject_mlx_defaults(body_bytes: Bytes) -> Bytes {
    let Ok(mut json) = serde_json::from_slice::<serde_json::Value>(&body_bytes) else {
        return body_bytes;
    };
    let Some(obj) = json.as_object_mut() else {
        return body_bytes;
    };
    let missing = |obj: &serde_json::Map<String, serde_json::Value>, key: &str| {
        obj.get(key).is_none_or(|v| v.is_null())
    };
    for (key, default) in [
        ("temperature", serde_json::json!(0.0)),
        ("top_p", serde_json::json!(1.0)),
        ("top_k", serde_json::json!(0)),
    ] {
        if missing(obj, key) {
            obj.insert(key.to_string(), default);
        }
    }
    if missing(obj, "max_tokens") && missing(obj, "max_completion_tokens") {
        obj.insert("max_tokens".to_string(), serde_json::json!(512));
    }
    serde_json::to_vec(&json).map(Bytes::from).unwrap_or(body_bytes)
}

/// Forward request to a local MLX-VLM server on a custom port (Sprint 51).
///
/// Skips hot-swap (each VLM server is pinned to one model — q4 or q8 — and
/// re-loading on each request would defeat the parallel-port pattern).
async fn handle_local_vlm_proxy(
    state: AppState,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body_bytes: Bytes,
    path: &str,
    model: &str,
    port: u16,
    start: std::time::Instant,
) -> Result<Response, StatusCode> {
    let target_base_url = format!("http://{}:{}", state.config.backend_host, port);
    let backend_url = format!("{}{}", target_base_url, path);

    tracing::info!("{} {} → {} (local-vlm, model={})", method, uri, backend_url, model);

    forward_request(
        &state,
        method,
        uri,
        headers,
        body_bytes,
        &backend_url,
        None,
        "local-vlm",
        model,
        start,
        None, // VLM has its own dedicated backend process; not gated in this cycle
    )
    .await
}

/// True if `tenant_id` appears in the comma-separated `list`. Pure helper so
/// the matching logic is unit-testable without touching process env.
fn local_only_list_contains(list: &str, tenant_id: &str) -> bool {
    list.split(',')
        .map(str::trim)
        .any(|t| !t.is_empty() && t == tenant_id)
}

/// Fail-CLOSED backstop for the local-only egress gate: true if `tenant_id` is
/// named in the `SKUGGI_LOCAL_ONLY_TENANTS` env var (comma-separated). Unlike
/// the DB-driven `pii_mode`, this holds even when MariaDB is unreachable — so a
/// DB outage / missing row / flaky cluster DNS cannot silently re-enable cloud
/// egress for a no-cloud tenant (e.g. asgard_medical).
fn tenant_in_local_only_allowlist(tenant_id: &str) -> bool {
    std::env::var("SKUGGI_LOCAL_ONLY_TENANTS")
        .ok()
        .map(|list| local_only_list_contains(&list, tenant_id))
        .unwrap_or(false)
}

/// Forward request to an external provider (OpenRouter, Gemini, OpenAI).
async fn handle_external_proxy(
    state: AppState,
    method: Method,
    headers: HeaderMap,
    body_bytes: Bytes,
    path: &str,
    provider: &str,
    model: &str,
    base_url: &str,
    api_key: &str,
    _original_model: &str,
    start: std::time::Instant,
) -> Result<Response, StatusCode> {
    // Rewrite the model field + run 🌑 Skuggi PII redaction (Sprint 50b).
    //
    // Mode resolution order (first match wins):
    //   1. `tenant_configs.pii_mode` for the tenant id in `X-Tenant-Id`
    //      header (cached 60s) — production path
    //   2. `SKUGGI_MODE` env var — fallback for tests / when MariaDB
    //      is unreachable / no tenant header
    //   3. default `mask-and-send` — never silently disable redaction
    //
    // Mode dispatch:
    //   - off            → skip redaction entirely
    //   - detect-only    → run detection, log, pass ORIGINAL payload
    //   - mask-and-send  → run detection, log, send REDACTED payload  ◄── default
    //   - block-on-pii   → run detection, log; if any PII found return 422
    use crate::tenant_config::{insert_audit, AuditEvent, PiiMode};
    let tenant_id = headers
        .get("x-tenant-id")
        .and_then(|v| v.to_str().ok())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string());
    let request_id = headers
        .get("x-request-id")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());

    let pii_mode = if let (Some(cache), Some(tid)) = (state.tenant_cfg.as_ref(), tenant_id.as_ref()) {
        cache.get_pii_mode(tid).await
    } else {
        // Fallback: env var (back-compat with v0 partial scaffolding)
        match std::env::var("SKUGGI_MODE").as_deref() {
            Ok("off") => PiiMode::Off,
            Ok(s) => PiiMode::from_db(s),
            Err(_) => PiiMode::MaskAndSend, // safe default
        }
    };

    // ── Fail-CLOSED backstop ────────────────────────────────────────────
    // The resolution above can degrade a local-only tenant to mask-and-send
    // when the DB is unreachable (tenant_cfg=None → SKUGGI_MODE fallback) or a
    // row is missing — silently ALLOWING cloud egress. For tenants named in
    // `SKUGGI_LOCAL_ONLY_TENANTS`, force LocalOnly regardless: the categorical
    // no-cloud guarantee must not depend on DB availability.
    let pii_mode = match tenant_id.as_deref() {
        Some(tid) if tenant_in_local_only_allowlist(tid) => PiiMode::LocalOnly,
        _ => pii_mode,
    };

    let skuggi_started = std::time::Instant::now();

    // ── LocalOnly egress gate (fail-closed) ─────────────────────────────
    // Categorical no-cloud policy (e.g. asgard_medical / Eir): reject ANY
    // external route BEFORE inspecting the payload. Unlike block-on-pii this
    // does NOT depend on the PII detector firing — patient data must never
    // leave the box even if Skuggi would have missed the PII. Local routes
    // never reach here, so this only blocks cloud egress.
    if pii_mode == PiiMode::LocalOnly {
        tracing::warn!(
            "🌑 skuggi[local-only] EGRESS BLOCKED tenant={:?} provider={} model={} — external routing forbidden for this tenant",
            tenant_id, provider, model
        );
        metrics::counter!("skuggi_egress_blocked_total").increment(1);
        if let (Some(cache), Some(tid)) = (state.tenant_cfg.as_ref(), tenant_id.as_ref()) {
            let pool = cache.pool().clone();
            let evt = AuditEvent {
                tenant_id: tid.clone(),
                request_id: request_id.clone(),
                provider: provider.to_string(),
                model: model.to_string(),
                mode: pii_mode,
                detections: Vec::new(),
                pii_total_count: 0,
                blocked: true,
                payload_bytes: body_bytes.len(),
                redacted_bytes: 0, // payload never sent
                duration: skuggi_started.elapsed(),
                detection_tier: "egress-gate",
            };
            tokio::spawn(async move { insert_audit(&pool, evt).await });
        }
        return Ok(Response::builder()
            .status(StatusCode::FORBIDDEN)
            .header("content-type", "application/json")
            .body(Body::from(
                serde_json::json!({"error": {
                    "message": format!(
                        "External provider '{}' is forbidden for this tenant (local-only policy). Use a local model.",
                        provider
                    ),
                    "type": "egress_blocked",
                    "code": "local_only"
                }})
                .to_string(),
            ))
            .unwrap());
    }

    // First parse + run redaction; we may need the detection list before
    // deciding whether to send the redacted body, the original body, or
    // reject with 422.
    let parsed_json = serde_json::from_slice::<serde_json::Value>(&body_bytes).ok();
    let (rewritten_body, skuggi_detections, skuggi_pii_total) = if let Some(mut json) = parsed_json {
        if let Some(obj) = json.as_object_mut() {
            obj.insert("model".to_string(), serde_json::Value::String(model.to_string()));
        }

        match pii_mode {
            // Blocked by the fail-closed egress gate above; never reaches here.
            PiiMode::LocalOnly => unreachable!("LocalOnly egress is blocked before redaction"),
            PiiMode::Off => {
                let body_bytes_out = serde_json::to_vec(&json).unwrap_or_else(|_| body_bytes.to_vec());
                (body_bytes_out, Vec::new(), 0usize)
            }
            PiiMode::DetectOnly => {
                // Detect on a clone; log; send the model-rewritten ORIGINAL.
                let mut probe = json.clone();
                let dets = crate::skuggi::redact_chat_body(&mut probe);
                let pii_total: usize = dets.iter().map(|d| d.count).sum();
                if pii_total > 0 {
                    let summary: Vec<String> = dets.iter()
                        .map(|d| format!("{}={}", d.category, d.count))
                        .collect();
                    tracing::info!(
                        "🌑 skuggi[detect-only] tenant={:?} provider={} model={} detections={} (NOT REDACTED)",
                        tenant_id, provider, model, summary.join(",")
                    );
                }
                let body_bytes_out = serde_json::to_vec(&json).unwrap_or_else(|_| body_bytes.to_vec());
                (body_bytes_out, dets, pii_total)
            }
            PiiMode::MaskAndSend => {
                let dets = crate::skuggi::redact_chat_body(&mut json);
                let pii_total: usize = dets.iter().map(|d| d.count).sum();
                if pii_total > 0 {
                    let summary: Vec<String> = dets.iter()
                        .map(|d| format!("{}={}", d.category, d.count))
                        .collect();
                    tracing::info!(
                        "🌑 skuggi[mask-and-send] tenant={:?} provider={} model={} detections={}",
                        tenant_id, provider, model, summary.join(",")
                    );
                }
                let body_bytes_out = serde_json::to_vec(&json).unwrap_or_else(|_| body_bytes.to_vec());
                (body_bytes_out, dets, pii_total)
            }
            PiiMode::BlockOnPii => {
                // Detect on a clone so the original survives if we decide to forward
                let mut probe = json.clone();
                let dets = crate::skuggi::redact_chat_body(&mut probe);
                let pii_total: usize = dets.iter().map(|d| d.count).sum();
                if pii_total > 0 {
                    let summary: Vec<String> = dets.iter()
                        .map(|d| format!("{}={}", d.category, d.count))
                        .collect();
                    tracing::warn!(
                        "🌑 skuggi[block-on-pii] BLOCKED tenant={:?} provider={} model={} detections={}",
                        tenant_id, provider, model, summary.join(",")
                    );
                    metrics::counter!("skuggi_blocked_total").increment(1);

                    // Audit even when blocked — compliance needs proof
                    // we caught it. Fire-and-forget so the 422 reply
                    // isn't held up by the DB.
                    if let (Some(cache), Some(tid)) = (state.tenant_cfg.as_ref(), tenant_id.as_ref()) {
                        let pool = cache.pool().clone();
                        let evt = AuditEvent {
                            tenant_id: tid.clone(),
                            request_id: request_id.clone(),
                            provider: provider.to_string(),
                            model: model.to_string(),
                            mode: pii_mode,
                            detections: dets,
                            pii_total_count: pii_total,
                            blocked: true,
                            payload_bytes: body_bytes.len(),
                            redacted_bytes: 0, // payload never sent
                            duration: skuggi_started.elapsed(),
                            detection_tier: "tier1",
                        };
                        tokio::spawn(async move { insert_audit(&pool, evt).await });
                    }
                    return Err(StatusCode::UNPROCESSABLE_ENTITY);
                }
                let body_bytes_out = serde_json::to_vec(&json).unwrap_or_else(|_| body_bytes.to_vec());
                (body_bytes_out, dets, pii_total)
            }
        }
    } else {
        // Body wasn't parseable JSON — pass through unchanged. Skuggi
        // doesn't operate on opaque payloads (image-uploads, multipart,
        // etc.); those are handled by the Syn OCR layer (`surface=image`).
        (body_bytes.to_vec(), Vec::new(), 0usize)
    };

    // Sprint 50b W2: Tier 2 NER (PyThaiNLP) — only when Tier 1 found
    // little/nothing AND payload is long Thai text. Cheap heuristic
    // gate keeps the 50-100ms NER call off the hot path for ~80% of
    // requests. Sidecar URL via PYTHAINLP_URL env; absent or
    // unreachable → fall back to Tier 1 result.
    let mut tier_used = "tier1";
    let mut combined_detections = skuggi_detections;
    let mut combined_pii_total = skuggi_pii_total;
    if pii_mode != PiiMode::Off {
        let raw_text = std::str::from_utf8(&body_bytes).unwrap_or("");
        if crate::skuggi::should_fire_tier2(raw_text, combined_pii_total) {
            match crate::skuggi::tier2_detect(&state.http_client, raw_text).await {
                Ok(Some(t2)) => {
                    let t2_total: usize = t2.detections.iter().map(|d| d.count).sum();
                    if t2_total > 0 {
                        for det in t2.detections {
                            // Map sidecar's stringly category to a stable &'static
                            // — anything outside the known set falls back to
                            // "thai_other" so audit rows never carry untrusted
                            // user-controlled strings into static memory.
                            let cat: &'static str = match det.category.as_str() {
                                "thai_person_name" => "thai_person_name",
                                "thai_address"     => "thai_address",
                                "thai_org"         => "thai_org",
                                _                  => "thai_other",
                            };
                            combined_detections.push(crate::skuggi::Detection {
                                category: cat,
                                count: det.count,
                            });
                        }
                        combined_pii_total += t2_total;
                        tier_used = "tier1+tier2";
                        tracing::info!(
                            "🌑 skuggi tier2 found {} additional PII items tenant={:?}",
                            t2_total, tenant_id
                        );
                    }
                }
                Ok(None) => {} // sidecar not configured
                Err(e) => tracing::warn!("🌑 skuggi tier2 call failed: {}", e),
            }
        }
    }

    let skuggi_duration = skuggi_started.elapsed();

    // Day-3 audit: every cloud-bound chat call logs one row for the
    // happy path (block-on-pii has its own pre-return insert above).
    // Skip audit when we have no tenant/cache context — env-var fallback
    // mode is for dev/test only and has no compliance requirement.
    if let (Some(cache), Some(tid)) = (state.tenant_cfg.as_ref(), tenant_id.as_ref()) {
        let pool = cache.pool().clone();
        let evt = AuditEvent {
            tenant_id: tid.clone(),
            request_id: request_id.clone(),
            provider: provider.to_string(),
            model: model.to_string(),
            mode: pii_mode,
            detections: combined_detections,
            pii_total_count: combined_pii_total,
            blocked: false,
            payload_bytes: body_bytes.len(),
            redacted_bytes: rewritten_body.len(),
            duration: skuggi_duration,
            detection_tier: tier_used,
        };
        tokio::spawn(async move { insert_audit(&pool, evt).await });
    }

    // Determine the correct path for the external provider
    let external_path = if path.contains("chat/completions") {
        "/chat/completions"
    } else if path.contains("completions") {
        "/completions"
    } else {
        path
    };

    let external_url = format!(
        "{}{}",
        base_url.trim_end_matches('/'),
        external_path
    );

    tracing::info!(
        "🌐 {} → {} (provider={}, model={})",
        method,
        external_url,
        provider,
        model
    );

    let uri_for_log: Uri = external_url.parse().unwrap_or_default();

    forward_request(
        &state,
        method,
        uri_for_log,
        headers,
        Bytes::from(rewritten_body),
        &external_url,
        Some(api_key),
        provider,
        model,
        start,
        None, // external providers manage their own capacity
    )
    .await
}

/// Shared request forwarding logic — handles both local and external targets.
async fn forward_request(
    state: &AppState,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body_bytes: Bytes,
    target_url: &str,
    auth_override: Option<&str>,
    provider: &str,
    model: &str,
    start: std::time::Instant,
    admit: Option<AdmitGuard>,
) -> Result<Response, StatusCode> {
    // Queue wait attributed to admission control (0 when ungated / uncontended).
    let queue_wait_ms = admit.as_ref().map(|g| g.queue_wait.as_millis() as u64);
    // Build the proxied request
    let mut req_builder = state
        .http_client
        .request(method.clone(), target_url)
        .body(body_bytes.clone());

    // Forward relevant headers
    for (key, value) in headers.iter() {
        let key_str = key.as_str();
        // Skip hop-by-hop headers and auth (we'll set our own)
        if key_str != "host"
            && key_str != "authorization"
            && key_str != "x-provider-key"
            && key_str != "content-length"
        {
            req_builder = req_builder.header(key.clone(), value.clone());
        }
    }

    // Set authorization
    if let Some(api_key) = auth_override {
        req_builder = req_builder.header("Authorization", format!("Bearer {}", api_key));
    }

    // Ensure content-type is set
    req_builder = req_builder.header("Content-Type", "application/json");

    // Send request to backend
    let backend_resp = match req_builder.send().await {
        Ok(resp) => resp,
        Err(e) => {
            tracing::error!("Backend request failed (provider={}): {}", provider, e);
            metrics::counter!("proxy_errors_total", "provider" => provider.to_string())
                .increment(1);
            return Err(StatusCode::BAD_GATEWAY);
        }
    };

    let status = backend_resp.status();
    let resp_headers = backend_resp.headers().clone();
    let content_type = resp_headers
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();

    let is_streaming = content_type.contains("text/event-stream");

    // Record base metrics
    let elapsed = start.elapsed();
    metrics::counter!("proxy_requests_total", "provider" => provider.to_string()).increment(1);
    metrics::histogram!("proxy_request_duration_seconds", "provider" => provider.to_string())
        .record(elapsed.as_secs_f64());

    if is_streaming {
        // Stream SSE response
        tracing::info!(
            "Streaming SSE response (provider={}, {}ms to first byte)",
            provider,
            elapsed.as_millis()
        );

        // Hold the admission guard for the WHOLE stream: `admit` is moved into
        // the per-chunk closure, so the permit/depth are released only when the
        // response body is fully consumed and dropped (not at first byte).
        let admit_hold = admit;
        let stream = backend_resp.bytes_stream().map(move |chunk| {
            let _keep = &admit_hold; // keep the guard alive until stream end
            chunk
                .map(|b| axum::body::Bytes::from(b.to_vec()))
                .map_err(|e| {
                    tracing::error!("Stream error: {}", e);
                    std::io::Error::new(std::io::ErrorKind::Other, e)
                })
        });

        let body = Body::from_stream(stream);

        let mut response = Response::builder().status(status.as_u16());

        for (key, value) in resp_headers.iter() {
            let key_str = key.as_str();
            if key_str != "transfer-encoding" {
                response = response.header(key.clone(), value.clone());
            }
        }
        if let Some(qw) = queue_wait_ms {
            response = response.header("x-heimdall-queue-wait-ms", qw.to_string());
        }

        Ok(response.body(body).unwrap())
    } else {
        // Regular JSON response
        let response_body = backend_resp.bytes().await.map_err(|e| {
            tracing::error!("Failed to read backend response: {}", e);
            StatusCode::BAD_GATEWAY
        })?;

        tracing::info!(
            "{} {} → {} (provider={}, {}ms, {} bytes)",
            method,
            uri,
            status,
            provider,
            elapsed.as_millis(),
            response_body.len()
        );

        // Record telemetry from response body (token usage, etc.)
        if let Ok(json) = serde_json::from_slice::<serde_json::Value>(&response_body) {
            telemetry::record_from_response(
                provider,
                model,
                "chat",
                &json,
                elapsed.as_millis() as u64,
                status.as_u16(),
            );
        }

        let mut response = Response::builder().status(status.as_u16());

        for (key, value) in resp_headers.iter() {
            let key_str = key.as_str();
            if key_str != "transfer-encoding"
                && key_str != "content-encoding"
                && key_str != "content-length"
            {
                response = response.header(key.clone(), value.clone());
            }
        }
        if let Some(qw) = queue_wait_ms {
            response = response.header("x-heimdall-queue-wait-ms", qw.to_string());
        }
        // `admit` (if any) is dropped here, after the full backend body was
        // read above — so the permit is held for the entire generation.

        Ok(response
            .body(Body::from(Bytes::from(response_body.to_vec())))
            .unwrap())
    }
}

pub fn routes() -> Router<AppState> {
    Router::new()
        // OpenAI-compatible endpoints
        .route("/v1/{*path}", any(proxy_handler))
}

#[cfg(test)]
mod tests {
    use super::local_only_list_contains;
    use crate::config::{AppConfig, BackendKind};
    use crate::AppState;
    use axum::{
        body::Body,
        http::{Request, StatusCode},
    };
    use std::sync::Arc;
    use tower::ServiceExt;
    use wiremock::{matchers::method, Mock, MockServer, ResponseTemplate};

    /// A project directory whose `scripts/hotswap.sh` only leaves a marker.
    struct FakeProject(std::path::PathBuf);

    impl FakeProject {
        fn new(tag: &str) -> Self {
            use std::os::unix::fs::PermissionsExt;
            let dir = std::env::temp_dir().join(format!("heimdall-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(dir.join("scripts")).unwrap();
            let script = dir.join("scripts/hotswap.sh");
            std::fs::write(&script, "#!/bin/sh\necho \"$1\" > swapped\n").unwrap();
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
            Self(dir)
        }

        fn swapped_to(&self) -> Option<String> {
            std::fs::read_to_string(self.0.join("swapped"))
                .ok()
                .map(|s| s.trim().to_string())
        }
    }

    impl Drop for FakeProject {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    async fn backend() -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"ok": true})))
            .mount(&server)
            .await;
        server
    }

    fn state(kind: BackendKind, project: &FakeProject, backend: &MockServer) -> AppState {
        let mut config = AppConfig::from_env();
        config.backend_kind = kind;
        config.backend_host = "127.0.0.1".into();
        config.backend_port = backend.address().port();
        config.llm_model = "gemma-4-26b".into();
        config.project_dir = project.0.to_string_lossy().into_owned();
        AppState {
            active_model: Arc::new(std::sync::RwLock::new(config.llm_model.clone())),
            config: Arc::new(config),
            http_client: reqwest::Client::new(),
            swap_lock: Arc::new(tokio::sync::Mutex::new(())),
            admission: Arc::new(crate::admission::Admission::from_env()),
            tenant_cfg: None,
            jwt_validator: None,
        }
    }

    async fn chat(state: AppState, body: serde_json::Value) -> (StatusCode, serde_json::Value) {
        let response = super::routes()
            .with_state(state)
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/chat/completions")
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 20).await.unwrap();
        (status, serde_json::from_slice(&bytes).unwrap_or_default())
    }

    #[tokio::test]
    async fn inference_backend_refuses_another_model_and_never_hot_swaps() {
        let project = FakeProject::new("inference-other");
        let backend = backend().await;
        // The long name is the same weights; it is still not the served name.
        for name in ["mlx-community/gemma-4-26b-a4b-it-4bit", "gemma-4-26B", "other"] {
            let (status, body) = chat(
                state(BackendKind::Inference, &project, &backend),
                serde_json::json!({"model": name, "messages": [{"role": "user", "content": "hi"}]}),
            )
            .await;
            assert_eq!(project.swapped_to(), None, "{name} ran hotswap.sh");
            assert_eq!(status, StatusCode::BAD_REQUEST, "{name}");
            assert_eq!(body["error"]["code"], "model_not_found", "{name}");
        }
        assert!(backend.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn inference_backend_forwards_the_served_model_with_thinking_off() {
        let project = FakeProject::new("inference-served");
        let backend = backend().await;
        let (status, _) = chat(
            state(BackendKind::Inference, &project, &backend),
            serde_json::json!({"model": "gemma-4-26b", "messages": [{"role": "user", "content": "hi"}]}),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(project.swapped_to(), None);
        let sent = backend.received_requests().await.unwrap();
        assert_eq!(sent.len(), 1);
        let sent: serde_json::Value = serde_json::from_slice(&sent[0].body).unwrap();
        assert_eq!(sent["chat_template_kwargs"]["enable_thinking"], false);
    }

    #[tokio::test]
    async fn inference_backend_keeps_the_mlx_defaults_for_missing_fields() {
        let project = FakeProject::new("inference-defaults");
        let backend = backend().await;
        let messages = serde_json::json!([{"role": "user", "content": "hi"}]);
        for body in [
            serde_json::json!({"model": "gemma-4-26b", "messages": messages}),
            serde_json::json!({"model": "gemma-4-26b", "messages": messages,
                "temperature": 0.3, "top_p": 0.9, "top_k": 5, "max_completion_tokens": 700}),
        ] {
            let (status, _) = chat(state(BackendKind::Inference, &project, &backend), body).await;
            assert_eq!(status, StatusCode::OK);
        }
        let sent: Vec<serde_json::Value> = backend
            .received_requests()
            .await
            .unwrap()
            .iter()
            .map(|r| serde_json::from_slice(&r.body).unwrap())
            .collect();
        assert_eq!(sent[0]["temperature"], 0.0);
        assert_eq!(sent[0]["top_p"], 1.0);
        assert_eq!(sent[0]["top_k"], 0);
        assert_eq!(sent[0]["max_tokens"], 512);
        // What the caller set is left alone; two token limits would be refused.
        assert_eq!(sent[1]["temperature"], 0.3);
        assert_eq!(sent[1]["top_p"], 0.9);
        assert_eq!(sent[1]["top_k"], 5);
        assert_eq!(sent[1]["max_completion_tokens"], 700);
        assert!(sent[1].get("max_tokens").is_none());
    }

    #[tokio::test]
    async fn mlx_backend_still_hot_swaps() {
        let project = FakeProject::new("mlx-other");
        let backend = backend().await;
        let (status, _) = chat(
            state(BackendKind::Mlx, &project, &backend),
            serde_json::json!({"model": "other", "messages": [{"role": "user", "content": "hi"}]}),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(project.swapped_to().as_deref(), Some("other"));
    }

    #[test]
    fn local_only_allowlist_matching() {
        assert!(local_only_list_contains("asgard_medical", "asgard_medical"));
        assert!(local_only_list_contains(
            "asgard_medical,asgard_surgical",
            "asgard_surgical"
        ));
        // whitespace around entries is tolerated
        assert!(local_only_list_contains(" asgard_medical , asgard_vor ", "asgard_vor"));
        // non-members and empties do not match
        assert!(!local_only_list_contains("asgard_medical", "asgard_vor"));
        assert!(!local_only_list_contains("", "asgard_medical"));
        assert!(!local_only_list_contains(",, ,", "asgard_medical"));
        // exact match only — no substring / prefix leakage
        assert!(!local_only_list_contains("asgard_medical_x", "asgard_medical"));
    }
}

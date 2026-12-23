//! Several reads through the host's connection bridge at once. The SDK's
//! `Host::call` makes one request after the other; here an unreachable
//! engine must cost one timeout, not four, and `latencyMs` is how long the
//! engine took, not the sum of its probes.

use octipus_plugin_sdk::Host;
use serde_json::Value;

/// The answer to each body of `POST /api/plugin-host/connections/get`, in order.
#[cfg(target_os = "wasi")]
pub fn read_all(host: &Host, bodies: &[Value]) -> Vec<Result<Value, String>> {
    // Every request is on its way before the first answer is awaited.
    let sent: Vec<_> = bodies.iter().map(|b| wasi_http::send(host, b)).collect();
    sent.into_iter()
        .map(|pending| wasi_http::receive(&pending?))
        .collect()
}

#[cfg(not(target_os = "wasi"))]
pub fn read_all(_host: &Host, bodies: &[Value]) -> Vec<Result<Value, String>> {
    let off = "the host API is only reachable from a wasm32-wasip2 build";
    bodies.iter().map(|_| Err(off.to_owned())).collect()
}

#[cfg(target_os = "wasi")]
mod wasi_http {
    use super::{Host, Value};
    use wasi::http::outgoing_handler;
    use wasi::http::types::{
        Fields, FutureIncomingResponse, Method, OutgoingBody, OutgoingRequest, RequestOptions,
        Scheme,
    };
    use wasi::io::streams::StreamError;

    /// Nanoseconds; the host itself gives up on a connection after 10 seconds.
    const TIMEOUT: u64 = 12_000_000_000;
    const MAX_RESPONSE: usize = 1_200_000;

    pub(super) fn send(host: &Host, body: &Value) -> Result<FutureIncomingResponse, String> {
        let (scheme, authority) = host.url.split_once("://").ok_or("bad host url")?;
        let bad = |what: &str| format!("invalid request {what}");
        let headers = Fields::from_list(&[
            (
                "authorization".to_owned(),
                format!("Bearer {}", host.token).into_bytes(),
            ),
            ("content-type".to_owned(), b"application/json".to_vec()),
        ])
        .map_err(|e| format!("{e:?}"))?;
        let request = OutgoingRequest::new(headers);
        let scheme = if scheme == "https" {
            Scheme::Https
        } else {
            Scheme::Http
        };
        request
            .set_method(&Method::Post)
            .map_err(|()| bad("method"))?;
        request
            .set_scheme(Some(&scheme))
            .map_err(|()| bad("scheme"))?;
        request
            .set_authority(Some(authority))
            .map_err(|()| bad("authority"))?;
        request
            .set_path_with_query(Some("/api/plugin-host/connections/get"))
            .map_err(|()| bad("path"))?;
        let options = RequestOptions::new();
        options
            .set_first_byte_timeout(Some(TIMEOUT))
            .map_err(|()| bad("timeout"))?;
        let out = request.body().map_err(|()| bad("body"))?;
        let pending =
            outgoing_handler::handle(request, Some(options)).map_err(|e| format!("{e:?}"))?;
        {
            let stream = out.write().map_err(|()| bad("body stream"))?;
            // `wasi:io` takes at most 4096 bytes per blocking write.
            for chunk in body.to_string().as_bytes().chunks(4096) {
                stream
                    .blocking_write_and_flush(chunk)
                    .map_err(|e| format!("{e:?}"))?;
            }
        }
        OutgoingBody::finish(out, None).map_err(|e| format!("{e:?}"))?;
        Ok(pending)
    }

    pub(super) fn receive(pending: &FutureIncomingResponse) -> Result<Value, String> {
        pending.subscribe().block();
        let response = pending
            .get()
            .ok_or("no response")?
            .map_err(|()| "response taken twice")?
            .map_err(|e| format!("Host bridge unreachable: {e:?}"))?;
        let status = response.status();
        let body = response.consume().map_err(|()| "no response body")?;
        let stream = body.stream().map_err(|()| "no response stream")?;
        let mut raw = Vec::new();
        loop {
            match stream.blocking_read(64 * 1024) {
                Ok(chunk) => raw.extend_from_slice(&chunk),
                Err(StreamError::Closed) => break,
                Err(e) => return Err(format!("{e:?}")),
            }
            if raw.len() > MAX_RESPONSE {
                return Err("Host response too large.".to_owned());
            }
        }
        let value: Value = serde_json::from_slice(&raw)
            .map_err(|_| "Host returned an invalid JSON response.".to_owned())?;
        if (200..300).contains(&status) {
            return Ok(value);
        }
        Err(value
            .get("error")
            .and_then(Value::as_str)
            .map_or_else(|| format!("Host bridge returned {status}"), str::to_owned))
    }
}

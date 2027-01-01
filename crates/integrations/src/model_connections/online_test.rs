//! One explicit non-streaming text request. Never expose headers, raw responses or transport errors.
use super::*;
use serde_json::{Value, json};
use std::{io::Read, time::Duration};
use zeroize::Zeroizing;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelTestError {
    Stale,
    Authorization,
    Budget,
    Rate,
    Timeout,
    Transport,
    Inference,
    Invalid,
    Unavailable,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelTestReply {
    reply: String,
    model: Option<String>,
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
}

/// The caller supplies a trusted normalized endpoint, never browser-provided connection settings.
pub fn test_direct_model(
    target: &NormalizedModelConnectionTargetV1,
    model: &str,
    message: &str,
    credential: Option<ModelConnectionProbeCredentialV1<'_>>,
) -> Result<ModelTestReply, ModelTestError> {
    use ModelTestError as Error;
    let protocol = target.candidate_target.upstream_protocol;
    let messages = json!([{"role":"user","content":message}]);
    let payload = match protocol {
        UpstreamProtocol::Responses => {
            json!({"model":model,"input":messages,"max_output_tokens":4096,"stream":false})
        }
        UpstreamProtocol::Messages | UpstreamProtocol::ChatCompletions => {
            json!({"model":model,"messages":messages,"max_tokens":4096,"stream":false})
        }
    };
    let client = network::client(Duration::from_secs(85), None).map_err(|_| Error::Transport)?;
    let mut request = client
        .post(target.request_url())
        .header(reqwest::header::HOST, target.host_header())
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body(serde_json::to_vec(&payload).map_err(|_| Error::Invalid)?);
    for (name, value) in target.directory_headers() {
        request = request.header(name.clone(), value.clone());
    }
    let secret = credential.as_ref().map(|c| c.secret.expose());
    if let Some(auth) = credential {
        request = probe::apply_authorization(request, auth).map_err(|_| Error::Authorization)?;
    }
    let response = request.send().map_err(|e| {
        if e.is_timeout() {
            Error::Timeout
        } else {
            Error::Transport
        }
    })?;
    match response.status().as_u16() {
        200..=299 => (),
        401 | 403 => return Err(Error::Authorization),
        429 => return Err(Error::Rate),
        408 | 504 => return Err(Error::Timeout),
        _ => return Err(Error::Inference),
    }
    let mut bytes = Zeroizing::new(Vec::new());
    response
        .take(DEFAULT_MODEL_CONNECTION_RESPONSE_LIMIT as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::TimedOut {
                Error::Timeout
            } else {
                Error::Transport
            }
        })?;
    if bytes.len() > DEFAULT_MODEL_CONNECTION_RESPONSE_LIMIT {
        return Err(Error::Invalid);
    }
    let value: Value = serde_json::from_slice(&bytes).map_err(|_| Error::Invalid)?;
    parse_reply(&value, protocol, secret)
}

fn parse_reply(
    value: &Value,
    protocol: UpstreamProtocol,
    secret: Option<&[u8]>,
) -> Result<ModelTestReply, ModelTestError> {
    use ModelTestError::Invalid;
    if !value["error"].is_null() || value["type"] == "error" {
        return Err(ModelTestError::Inference);
    }
    let content = |block: &Value, kind: &str| -> String {
        block["content"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|part| part["type"] == kind)
            .filter_map(|part| part["text"].as_str())
            .collect()
    };
    let reply = match protocol {
        UpstreamProtocol::Responses => {
            if !value["status"].is_null() && value["status"] != "completed" {
                return Err(ModelTestError::Inference);
            }
            value["output"]
                .as_array()
                .ok_or(Invalid)?
                .iter()
                .filter(|item| item["type"] == "message" && item["role"] == "assistant")
                .map(|item| content(item, "output_text"))
                .collect()
        }
        UpstreamProtocol::Messages if value["role"] == "assistant" => content(value, "text"),
        UpstreamProtocol::Messages => return Err(Invalid),
        UpstreamProtocol::ChatCompletions => {
            let message = &value["choices"][0]["message"];
            if message["role"] != "assistant" {
                return Err(Invalid);
            }
            message["content"]
                .as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| content(message, "text"))
        }
    };
    let model = value["model"].as_str().filter(|m| !m.is_empty());
    let echoes_key = |text: &str| {
        secret.is_some_and(|key| {
            !key.is_empty() && text.as_bytes().windows(key.len()).any(|w| w == key)
        })
    };
    if reply.trim().is_empty() || echoes_key(&reply) || model.is_some_and(echoes_key) {
        return Err(Invalid);
    }
    let usage = &value["usage"];
    let (input, output) = if protocol == UpstreamProtocol::ChatCompletions {
        ("prompt_tokens", "completion_tokens")
    } else {
        ("input_tokens", "output_tokens")
    };
    Ok(ModelTestReply {
        reply,
        model: model.map(str::to_owned),
        input_tokens: usage[input].as_u64(),
        output_tokens: usage[output].as_u64(),
    })
}

#[cfg(test)]
mod tests;

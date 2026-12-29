use bytes::Bytes;
use serde::de::{self, Deserialize, Deserializer, MapAccess, SeqAccess, Visitor};
use serde_json::{json, Value};

use super::selection::{HostedModel, Route};
use super::{Instructions, Language, Refusal, Status};
use crate::storage::CorrectionReport;

/// The output cap of the local models, which share their context with the request.
pub(super) const LOCAL_TOKENS: usize = 144;
/// The largest output cap for an answer of a hosted model.
const HOSTED_TOKENS: usize = 9 * 1024;
/// The longest text, in bytes, that a hosted model gets although its escaped answer may need more
/// than `HOSTED_TOKENS`.
const ALWAYS_ANSWERED: usize = 4 * 1024;

pub(super) fn request(
    route: Route,
    text: &str,
    language: Language,
    instructions: &Instructions,
) -> Option<Vec<u8>> {
    let (system, user) = instructions.compose(route, language, text);
    if matches!(route, Route::Hosted(_))
        && text.len() > ALWAYS_ANSWERED
        && answer_tokens(&user) > HOSTED_TOKENS
    {
        return None;
    }
    // Bound both layers of escaping and even non-prompt fields before dispatch.
    let bytes = body(route, &system, &user);
    (bytes.len() <= route.limits().request).then_some(bytes)
}

/// The room for an answer to `user`, which holds the text as the answer has to write it. A token
/// stands for at least one byte, so the bytes of the text and an eighth more leave room for an edit.
fn answer_tokens(user: &str) -> usize {
    user.len() + user.len() / 8
}

/// The output cap of `route` for an answer to `user`. A cap that is too small would cut the answer.
fn output_cap(route: Route, user: &str) -> usize {
    let answer = |least| answer_tokens(user).clamp(least, HOSTED_TOKENS);
    match route {
        Route::Onivo | Route::S1 => LOCAL_TOKENS,
        Route::Hosted(HostedModel::Luna) => answer(144),
        Route::Hosted(HostedModel::Haiku) => answer(256),
        // Groq does not say whether hidden reasoning uses the cap, so this leaves room for it. The
        // whole cap is between 512 and 10,240.
        Route::Hosted(HostedModel::Gpt) => {
            let answer = answer(144);
            answer + (answer / 9).max(368)
        }
    }
}

/// The only shape a schema-bound answer may have.
fn schema() -> Value {
    json!({
        "type": "object", "properties": {"dictation": {"type": "string"}},
        "required": ["dictation"], "additionalProperties": false
    })
}

pub(super) fn serialize(
    route: Route,
    text: &str,
    language: Language,
    instructions: &Instructions,
) -> Vec<u8> {
    let (system, user) = instructions.compose(route, language, text);
    body(route, &system, &user)
}

fn body(route: Route, system: &str, user: &str) -> Vec<u8> {
    let tokens = output_cap(route, user);
    let mut payload = match route {
        Route::S1 => json!({"chat_template_kwargs":{"enable_thinking":false},"temperature":0}),
        Route::Onivo => json!({
            "chat_template_kwargs": {"enable_thinking": false},
            "min_p": 0.0, "presence_penalty": 0.0, "repeat_penalty": 1.0,
            "seed": 42, "temperature": 0.0, "top_k": 20, "top_p": 1.0,
            "response_format": {"type": "json_schema", "json_schema": {
                "name": "dictation", "strict": true, "schema": schema()
            }}
        }),
        Route::Hosted(HostedModel::Gpt) => json!({
            "reasoning_effort": "low", "include_reasoning": false,
            "response_format": {"type": "json_schema", "json_schema": {
                "name": "dictation", "strict": true, "schema": schema()
            }}
        }),
        // Haiku thinks unless told otherwise. Anthropic rejects any other field in `thinking`.
        Route::Hosted(HostedModel::Haiku) => json!({
            "thinking": {"type": "disabled"},
            "output_config": {
                "effort": "low", "format": {"type": "json_schema", "schema": schema()}
            }
        }),
        // OpenAI reasons, keeps the request and may pick a dearer tier unless told otherwise.
        Route::Hosted(HostedModel::Luna) => json!({
            "reasoning": {"effort": "none"}, "store": false, "service_tier": "default",
            "text": {"format": {
                "type": "json_schema", "name": "dictation", "strict": true, "schema": schema()
            }}
        }),
    };
    payload["model"] = json!(route.id());
    match route {
        Route::Onivo | Route::S1 | Route::Hosted(HostedModel::Gpt) => {
            payload["messages"] = json!([
                {"role":"system", "content":system}, {"role":"user", "content":user}
            ]);
        }
        Route::Hosted(HostedModel::Haiku) => {
            payload["system"] = json!(system);
            payload["messages"] = json!([{"role":"user", "content":user}]);
        }
        Route::Hosted(HostedModel::Luna) => {
            payload["instructions"] = json!(system);
            payload["input"] = json!(user);
        }
    }
    payload["stream"] = json!(false);
    let cap = match route {
        Route::Onivo | Route::S1 | Route::Hosted(HostedModel::Haiku) => "max_tokens",
        Route::Hosted(HostedModel::Luna) => "max_output_tokens",
        Route::Hosted(HostedModel::Gpt) => "max_completion_tokens",
    };
    payload[cap] = json!(tokens);
    payload.to_string().into_bytes()
}

pub(super) trait Reader {
    fn chunk(&mut self) -> impl std::future::Future<Output = Result<Option<Bytes>, ()>> + Send;
}
impl Reader for reqwest::Response {
    async fn chunk(&mut self) -> Result<Option<Bytes>, ()> {
        self.chunk().await.map_err(|_| ())
    }
}
/// The whole body, unless it is longer than `limit` bytes.
pub(super) async fn bounded(mut reader: impl Reader, limit: usize) -> Result<Vec<u8>, Refusal> {
    let mut bytes = Vec::new();
    while let Some(chunk) = reader.chunk().await.map_err(|()| Refusal::Transport)? {
        if chunk.len() > limit - bytes.len() {
            return Err(Refusal::ReplyTooLarge);
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

/// The text of a finished reply. Any other reply is `Malformed`, or `Cut` when the provider of a
/// hosted model says that it stopped at the output cap. What the reply says about its usage comes
/// with it, also when the text is of no use.
pub(super) fn reply(route: Route, bytes: &[u8]) -> (Result<String, Status>, CorrectionReport) {
    let outer = (bytes.len() <= route.limits().reply)
        .then(|| serde_json::from_slice(bytes).ok())
        .flatten();
    let Some(Json(outer)) = outer else {
        return (Err(Status::Malformed), CorrectionReport::default());
    };
    // The text may be refused, and what the provider counted stays.
    let report = reported(route, &outer);
    (text(route, &outer), report)
}

/// The tokens that the model says it used. Each number stands on its own.
fn reported(route: Route, outer: &Value) -> CorrectionReport {
    // The database holds signed 64-bit integers.
    let count = |path| {
        let count = outer["usage"].pointer(path)?.as_u64()?;
        i64::try_from(count).is_ok().then_some(count)
    };
    let mut report = match route {
        Route::Onivo | Route::S1 | Route::Hosted(HostedModel::Gpt) => CorrectionReport {
            input: count("/prompt_tokens"),
            cached_input: count("/prompt_tokens_details/cached_tokens"),
            cache_write: None,
            output: count("/completion_tokens"),
        },
        Route::Hosted(HostedModel::Haiku) => CorrectionReport {
            input: count("/input_tokens"),
            cached_input: count("/cache_read_input_tokens"),
            cache_write: count("/cache_creation_input_tokens"),
            output: count("/output_tokens"),
        },
        Route::Hosted(HostedModel::Luna) => CorrectionReport {
            input: count("/input_tokens"),
            cached_input: count("/input_tokens_details/cached_tokens"),
            cache_write: None,
            output: count("/output_tokens"),
        },
    };
    let hosted = match route {
        Route::Hosted(model) => Some(model),
        Route::Onivo | Route::S1 => None,
    };
    if !report.cached_fits(hosted) {
        report.cached_input = None;
    }
    report
}

fn text(route: Route, outer: &Value) -> Result<String, Status> {
    if outer.get("error").is_some_and(|v| !v.is_null()) || outer.get("delta").is_some() {
        return Err(Status::Malformed);
    }
    if cut(route, outer) {
        return Err(Status::Cut);
    }
    finished(route, outer).ok_or(Status::Malformed)
}

fn cut(route: Route, outer: &Value) -> bool {
    match route {
        Route::Hosted(HostedModel::Haiku) => outer["stop_reason"] == "max_tokens",
        Route::Hosted(HostedModel::Luna) => {
            outer["status"] == "incomplete"
                && outer["incomplete_details"]["reason"] == "max_output_tokens"
        }
        // Groq does not document this value. It is assumed from the OpenAI-compatible shape.
        Route::Hosted(HostedModel::Gpt) => outer["choices"][0]["finish_reason"] == "length",
        Route::Onivo | Route::S1 => false,
    }
}

fn finished(route: Route, outer: &Value) -> Option<String> {
    let content = match route {
        Route::Hosted(HostedModel::Haiku) => anthropic(outer)?,
        Route::Hosted(HostedModel::Luna) => responses(outer)?,
        Route::Onivo | Route::S1 | Route::Hosted(HostedModel::Gpt) => chat(outer)?,
    };
    let inner;
    let text = if route == Route::S1 {
        content
    } else {
        let Json(value) = serde_json::from_str(content).ok()?;
        inner = value;
        if inner.as_object()?.len() != 1 {
            return None;
        }
        inner.get("dictation")?.as_str()?
    };
    (!text.trim().is_empty() && !text.contains('\0')).then(|| text.to_owned())
}

// A complete frame contains no other quote, so matches cannot overlap.
pub(super) fn response_frames(text: &str) -> usize {
    text.split(['\'', '"'])
        .skip(1)
        .filter(|tail| {
            ["}", "-->", "}", "{", "dictation", "="]
                .into_iter()
                .try_fold(*tail, |rest, token| {
                    rest.trim_start_matches([' ', '\t']).strip_prefix(token)
                })
                .is_some()
        })
        .count()
}

fn anthropic(outer: &Value) -> Option<&str> {
    if outer.get("type")? != "message"
        || outer.get("role")? != "assistant"
        || outer.get("stop_reason")? != "end_turn"
        || outer.get("choices").is_some()
    {
        return None;
    }
    let mut text = None;
    for block in outer.get("content")?.as_array()? {
        match block.get("type")?.as_str()? {
            "text" if text.is_none() => text = Some(block.get("text")?.as_str()?),
            "thinking" if block.get("thinking")?.is_string() && block.get("text").is_none() => (),
            "redacted_thinking"
                if block.get("data")?.is_string() && block.get("text").is_none() => {}
            _ => return None,
        }
    }
    text
}

/// OpenAI may put reasoning and commentary around the answer, so the first item proves nothing.
/// The answer is the one finished final message, holding one text and nothing else.
fn responses(outer: &Value) -> Option<&str> {
    if outer.get("object")? != "response"
        || outer.get("status")? != "completed"
        || outer
            .get("incomplete_details")
            .is_some_and(|v| !v.is_null())
        || outer.get("choices").is_some()
        || outer.get("content").is_some()
    {
        return None;
    }
    let mut answer = None;
    for item in outer.get("output")?.as_array()? {
        match (item.get("type")?.as_str()?, item.get("phase")) {
            ("reasoning", _) => continue,
            ("message", Some(phase)) if phase == "commentary" => continue,
            ("message", None | Some(Value::Null)) => (),
            ("message", Some(phase)) if phase == "final_answer" => (),
            _ => return None,
        }
        if answer.is_some()
            || item.get("role")? != "assistant"
            || item.get("status")? != "completed"
        {
            return None;
        }
        let [part] = item.get("content")?.as_array()?.as_slice() else {
            return None;
        };
        if part.get("type")? != "output_text" {
            return None;
        }
        answer = Some(part.get("text")?.as_str()?);
    }
    answer
}

fn chat(outer: &Value) -> Option<&str> {
    let [choice] = outer.get("choices")?.as_array()?.as_slice() else {
        return None;
    };
    let message = choice.get("message")?;
    if outer.get("content").is_some()
        || outer
            .get("object")
            .is_some_and(|object| object != "chat.completion")
        || message.get("delta").is_some()
        || choice.get("delta").is_some()
        || choice.get("index").is_some_and(|index| index != 0)
        || choice.get("finish_reason")? != "stop"
        || message.get("role")? != "assistant"
        || ["tool_calls", "function_call", "refusal"]
            .iter()
            .any(|field| message.get(field).is_some_and(|v| !v.is_null()))
    {
        return None;
    }
    message.get("content")?.as_str()
}

// serde_json::Value alone silently overwrites duplicate keys. Reject them
// before inspecting the envelope, including escaped aliases and nested keys.
struct Json(Value);

impl<'de> Deserialize<'de> for Json {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        d.deserialize_any(Unique)
    }
}

struct Unique;
impl<'de> Visitor<'de> for Unique {
    type Value = Json;

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("JSON with unique object fields")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Json, A::Error> {
        let mut fields = serde_json::Map::new();
        while let Some(key) = map.next_key::<String>()? {
            if fields.contains_key(&key) {
                return Err(de::Error::custom("duplicate field"));
            }
            fields.insert(key, map.next_value::<Json>()?.0);
        }
        Ok(Json(Value::Object(fields)))
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Json, A::Error> {
        let mut items = Vec::new();
        while let Some(Json(v)) = seq.next_element()? {
            items.push(v);
        }
        Ok(Json(Value::Array(items)))
    }

    fn visit_str<E>(self, v: &str) -> Result<Json, E> {
        Ok(Json(v.into()))
    }
    fn visit_unit<E>(self) -> Result<Json, E> {
        Ok(Json(Value::Null))
    }
    fn visit_bool<E>(self, v: bool) -> Result<Json, E> {
        Ok(Json(v.into()))
    }
    fn visit_u64<E>(self, v: u64) -> Result<Json, E> {
        Ok(Json(v.into()))
    }
    fn visit_i64<E>(self, v: i64) -> Result<Json, E> {
        Ok(Json(v.into()))
    }
    fn visit_f64<E>(self, v: f64) -> Result<Json, E> {
        Ok(Json(v.into()))
    }
}

#[cfg(any(all(test, unix), all(target_os = "macos", target_arch = "aarch64")))]
pub(super) fn client(socket: &std::path::Path) -> Result<reqwest::Client, ()> {
    reqwest::Client::builder()
        .unix_socket(socket.to_path_buf())
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .no_gzip()
        .no_brotli()
        .no_deflate()
        .no_zstd()
        .build()
        .map_err(|_| ())
}

#[cfg(any(all(test, unix), all(target_os = "macos", target_arch = "aarch64")))]
pub(super) async fn send(
    client: reqwest::Client,
    body: Vec<u8>,
) -> std::result::Result<Vec<u8>, ()> {
    let response = client
        .post("http://localhost/v1/chat/completions")
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body(body)
        .send()
        .await
        .map_err(|_| ())?;
    if response.status() != reqwest::StatusCode::OK {
        return Err(());
    }
    let limit = super::selection::LOCAL.reply;
    bounded(response, limit).await.map_err(|_| ())
}

#[cfg(any(all(test, unix), all(target_os = "macos", target_arch = "aarch64")))]
pub(super) async fn warmup_route(client: &reqwest::Client, route: Route) -> Result<(), ()> {
    let body = request(
        route,
        "we are checking the local microphone",
        Language::English,
        &Instructions::Low,
    )
    .ok_or(())?;
    let bytes = send(client.clone(), body).await?;
    reply(route, &bytes).0.map_err(|_| ())?;
    Ok(())
}

#[cfg(all(test, unix))]
pub(super) async fn warmup(client: &reqwest::Client) -> Result<(), ()> {
    warmup_route(client, Route::Onivo).await
}

//! The chat in the query panel: the user asks in plain language, and Claude
//! answers by calling the same tools Claude Code gets over MCP
//! (`tools.rs`): reading the schema, running queries, drawing results in
//! the graph and reading the selection.
//!
//! Each turn is a loop over the Claude Messages API: send the conversation,
//! run the tools Claude asks for, send their results, until Claude answers
//! without asking for a tool. Progress is reported as [`ChatEvent`]s.

use std::time::Duration;

use serde_json::{Value as Json, json};
use tokio::sync::mpsc;

use crate::Error;
use crate::config::ChatConfig;
use crate::secret;
use crate::tools::{self, Caller, Shared};

pub const API_URL: &str = "https://api.anthropic.com/v1/messages";
const API_VERSION: &str = "2026-10-21";
/// Lets the API retry a declined request on another model by itself.
const FALLBACK_BETA: &str = "server-side-fallback-2026-07-01";
const MAX_TOKENS: u32 = 16_000;
const TIMEOUT: Duration = Duration::from_secs(300);
/// Most requests in one turn, so a confused loop can't run up a bill.
const MAX_STEPS: usize = 30;

const SYSTEM_PROMPT: &str = "\
You are Claude, inside SurrealDB Explorer: a desktop app that shows a SurrealDB database as a graph. \
You talk with the user in a chat next to the app's query panel, and you use tools to read the \
database and to draw in the app's window.

How to work:
- Call get_schema before writing your first query, unless the conversation already has it.
- Use query to explore and check, and show to draw the answer, so the user sees it in the graph. \
show also puts the query in the query panel's editor, where the user can change and run it again.
- When the user says \"this\" or \"the selected\" record, call get_selection.
- Queries that change data need the user's OK in the window. Write only when the user clearly asks \
for a change.

SurrealQL (SurrealDB 3/4 syntax):
- Record ids look like `table:key`, for example `person:alice`. Ordinary records are drawn as nodes, \
and records of relation tables (with `in` and `out`) as edges.
- Follow relations with arrows: `->knows->person` (outgoing), `<-knows<-person` (incoming), \
`<->knows<->person` (either direction).
- Tables can be large. Start from the specific records the question names and follow arrows from \
there, rather than scanning a whole relation table with conditions like `WHERE in.name = ...`. Use \
LIMIT while exploring.
- Selecting from a table that doesn't exist is an error. Don't use transactions or USE.
- For show, return whole records or their ids, not just names. To show paths as rows (like Neo4j), \
return one array per path, alternating records and the relations between them: \
`[person:1, acted_in:x, movie:2]`.

Your replies appear in a narrow chat panel as plain text: keep them short, and don't use Markdown \
headings, tables or bold. Say what you found, and mention when you drew something in the graph.";

/// The model's reply and tools, as the chat shows them.
#[derive(Debug, Clone)]
pub enum ChatEvent {
    /// Text Claude wrote.
    Text(String),
    /// A tool Claude is calling, described for the user.
    Step(String),
    /// The turn ended; the conversation now, to send with the next question.
    Done(Vec<Json>),
    /// The turn failed; the conversation is kept as it was before it.
    Failed(String),
}

/// Asks Claude. Cheap to clone. Holds the API key, which `Debug` hides.
#[derive(Clone)]
pub struct Claude {
    http: reqwest::Client,
    /// The Messages API endpoint; a stand-in in tests.
    url: String,
    key: String,
    model: String,
    effort: String,
}

impl std::fmt::Debug for Claude {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Claude {{ model: {}, key: <hidden> }}", self.model)
    }
}

impl Claude {
    /// Reads the API key: `api_key` from the settings (a 1Password
    /// reference or the key itself), else `ANTHROPIC_API_KEY`. Blocks while
    /// 1Password asks for approval, so call it off the UI thread.
    pub fn connect(config: &ChatConfig) -> Result<Claude, Error> {
        let configured = config.api_key.trim();
        let key = if secret::is_1password_reference(configured) {
            secret::read_1password(configured)?
        } else if !configured.is_empty() {
            configured.to_string()
        } else {
            match std::env::var("ANTHROPIC_API_KEY") {
                Ok(key) if !key.trim().is_empty() => key.trim().to_string(),
                _ => {
                    return Err("No Claude API key is set. Put a 1Password reference to it (op://…) in \
                                [chat] api_key in config.toml, or set ANTHROPIC_API_KEY."
                        .into());
                }
            }
        };
        Ok(Claude::new(API_URL, key, &config.model, &config.effort))
    }

    /// Asks the Messages API at `url` (the real one is [`API_URL`]).
    pub fn new(url: &str, key: String, model: &str, effort: &str) -> Claude {
        Claude { http: reqwest::Client::new(), url: url.into(), key, model: model.into(), effort: effort.into() }
    }

    /// One turn: `history` is the conversation so far, ending with the
    /// user's new message. Sends events until `Done` or `Failed`.
    pub async fn turn(&self, shared: &Shared, mut history: Vec<Json>, events: mpsc::UnboundedSender<ChatEvent>) {
        let tools: Vec<Json> = tools::specs()
            .into_iter()
            .map(|s| json!({ "name": s.name, "description": s.description, "input_schema": api_schema(&s.input_schema) }))
            .collect();
        for _ in 0..MAX_STEPS {
            let body = match self.send(&request_body(&self.model, &self.effort, &tools, &history)).await {
                Ok(body) => body,
                Err(e) => {
                    let _ = events.send(ChatEvent::Failed(e.to_string()));
                    return;
                }
            };
            let stop = body["stop_reason"].as_str().unwrap_or_default().to_string();
            if stop == "refusal" {
                let _ = events.send(ChatEvent::Failed("Claude declined to answer this.".into()));
                return;
            }
            let content = body["content"].as_array().cloned().unwrap_or_default();
            for block in &content {
                if block["type"] == "text"
                    && let Some(text) = block["text"].as_str().map(str::trim).filter(|t| !t.is_empty())
                {
                    let _ = events.send(ChatEvent::Text(text.to_string()));
                }
            }
            tracing::info!(
                model = body["model"].as_str().unwrap_or_default(),
                stop_reason = %stop,
                input_tokens = body["usage"]["input_tokens"].as_u64().unwrap_or(0),
                cache_read = body["usage"]["cache_read_input_tokens"].as_u64().unwrap_or(0),
                output_tokens = body["usage"]["output_tokens"].as_u64().unwrap_or(0),
                "Claude answered"
            );
            // The whole content goes back, thinking blocks included, unchanged.
            history.push(json!({ "role": "assistant", "content": content }));
            match stop.as_str() {
                "tool_use" => {}
                // A long server-side step was paused: send the conversation again to go on.
                "pause_turn" => continue,
                "max_tokens" => {
                    let _ = events.send(ChatEvent::Failed("Claude's answer was too long and got cut off.".into()));
                    return;
                }
                _ => {
                    let _ = events.send(ChatEvent::Done(history));
                    return;
                }
            }
            let mut results = Vec::new();
            for block in content.iter().filter(|b| b["type"] == "tool_use") {
                let name = block["name"].as_str().unwrap_or_default();
                let input = block["input"].clone();
                let _ = events.send(ChatEvent::Step(describe_call(name, &input)));
                let (text, is_error) = match tools::call(shared, Caller::Chat, name, input).await {
                    Ok(output) => (output.text, output.is_error),
                    Err(e) => (e.to_string(), true),
                };
                results.push(json!({
                    "type": "tool_result",
                    "tool_use_id": block["id"],
                    "content": text,
                    "is_error": is_error,
                }));
            }
            history.push(json!({ "role": "user", "content": results }));
        }
        let _ = events.send(ChatEvent::Failed(format!(
            "Claude took more than {MAX_STEPS} steps without finishing, so it was stopped."
        )));
    }

    async fn send(&self, body: &Json) -> Result<Json, Error> {
        let response = self
            .http
            .post(&self.url)
            .timeout(TIMEOUT)
            .header("x-api-key", &self.key)
            .header("anthropic-version", API_VERSION)
            .header("anthropic-beta", FALLBACK_BETA)
            .json(body)
            .send()
            .await
            .map_err(|e| format!("could not reach the Claude API: {e}"))?;
        let status = response.status();
        let body: Json = response
            .json()
            .await
            .map_err(|e| format!("the Claude API sent an unreadable reply ({status}): {e}"))?;
        if !status.is_success() {
            return Err(api_error(status, &body).into());
        }
        Ok(body)
    }
}

/// The user's message: their words, and the query in the editor when there
/// is one, since they may ask to change it.
pub fn user_message(text: &str, editor_query: &str) -> Json {
    let editor_query = editor_query.trim();
    let content = if editor_query.is_empty() {
        text.to_string()
    } else {
        format!("{text}\n\n<editor_query>\n{editor_query}\n</editor_query>\n(The query in the app's editor now, in case my message refers to it.)")
    };
    json!({ "role": "user", "content": content })
}

pub fn request_body(model: &str, effort: &str, tools: &[Json], history: &[Json]) -> Json {
    let mut body = json!({
        "model": model,
        "max_tokens": MAX_TOKENS,
        "system": SYSTEM_PROMPT,
        "tools": tools,
        "messages": history,
        "output_config": { "effort": effort },
        // Caches the conversation so far, so each step pays only for what's new.
        "cache_control": { "type": "ephemeral" },
    });
    // If a safety classifier declines, the API retries on the model it
    // recommends. Haiku has no server-side fallback.
    if !model.contains("haiku") {
        body["fallbacks"] = json!("default");
    }
    body
}

/// The tool's input schema without the keys the Messages API doesn't need.
fn api_schema(schema: &rmcp::model::JsonObject) -> Json {
    let mut schema = schema.clone();
    schema.remove("$schema");
    schema.remove("title");
    Json::Object(schema)
}

/// A tool call as a line in the chat, such as `Ran a query: SELECT …`.
pub fn describe_call(name: &str, input: &Json) -> String {
    let arg = |key: &str| input[key].as_str().unwrap_or_default().trim().to_string();
    match name {
        "get_schema" => "Read the schema".into(),
        "query" => format!("Query: {}", arg("query")),
        "show" => format!("Drew in the graph: {}", arg("query")),
        "get_selection" => "Read your selection".into(),
        "select_record" => format!("Selected {}", arg("id")),
        "scroll_graph" => format!("Scrolled to {}", arg("to")),
        "overview" => "Showed the whole database".into(),
        other => format!("Used {other}"),
    }
}

/// A readable message for an error reply.
fn api_error(status: reqwest::StatusCode, body: &Json) -> String {
    let message = body["error"]["message"].as_str().unwrap_or("no details");
    match status.as_u16() {
        401 => format!("The Claude API rejected the API key: {message}"),
        429 => format!("Too many requests or spend limit reached: {message}"),
        529 => format!("The Claude API is overloaded; try again in a moment: {message}"),
        _ => format!("The Claude API returned an error ({status}): {message}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_request_offers_the_shared_tools() {
        let tools: Vec<Json> = tools::specs()
            .into_iter()
            .map(|s| json!({ "name": s.name, "input_schema": api_schema(&s.input_schema) }))
            .collect();
        let history = vec![user_message("who does alice know?", "")];
        let body = request_body("claude-opus-5-5", "medium", &tools, &history);
        assert_eq!(body["model"], "claude-opus-5-5");
        assert_eq!(body["fallbacks"], "default");
        assert_eq!(body["output_config"]["effort"], "medium");
        assert_eq!(body["tools"].as_array().unwrap().len(), tools::specs().len());
        let query = body["tools"].as_array().unwrap().iter().find(|t| t["name"] == "query").unwrap();
        assert_eq!(query["input_schema"]["type"], "object");
        assert!(query["input_schema"].get("$schema").is_none());
        assert_eq!(body["messages"][0]["content"], "who does alice know?");
    }

    #[test]
    fn the_editor_query_goes_with_the_message() {
        let message = user_message("also their age", "SELECT name FROM person;\n");
        let content = message["content"].as_str().unwrap();
        assert!(content.starts_with("also their age\n\n<editor_query>\nSELECT name FROM person;\n</editor_query>"));
    }

    #[test]
    fn tool_calls_read_as_steps() {
        assert_eq!(describe_call("query", &json!({"query": " SELECT 1; "})), "Query: SELECT 1;");
        assert_eq!(describe_call("get_schema", &json!({})), "Read the schema");
    }
}

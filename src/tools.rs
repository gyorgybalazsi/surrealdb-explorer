//! The tools Claude uses to read the database and draw in the window. Two
//! callers share them: the MCP server (`mcp.rs`), through which Claude Code
//! calls them, and the chat in the query panel (`chat.rs`), which calls
//! them for Claude in the app itself.
//!
//! Each tool has a name, a description and a JSON Schema for its input
//! ([`specs`]), and [`call`] runs one by name. Queries run as the read-only
//! viewer user when one is set, so the server refuses writes. A query that
//! would change data runs only after the user allows it in the window, and
//! then as the app's main user.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use rmcp::handler::server::common::schema_for_type;
use rmcp::model::JsonObject;
use rmcp::schemars;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use tokio::sync::{mpsc, oneshot};

use crate::db::{Database, Queries};
use crate::graph::{self, ResultGraph};
use crate::query::{self, QueryOutcome, is_read_only};
use crate::schema::describe;

/// Results longer than this are cut before they are sent back, so a huge
/// result can't flood the conversation.
const MAX_RESULT_CHARS: usize = 100_000;
/// How long a write waits for the user to allow it in the window.
const APPROVAL_TIMEOUT: Duration = Duration::from_secs(300);
/// How long a tool waits for the window to answer.
const WINDOW_TIMEOUT: Duration = Duration::from_secs(10);

/// Who is calling a tool: shown to the user when it asks for something.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Caller {
    /// Claude Code, over the MCP server.
    ClaudeCode,
    /// Claude in the app's chat.
    Chat,
}

impl Caller {
    pub fn name(self) -> &'static str {
        match self {
            Caller::ClaudeCode => "Claude Code",
            Caller::Chat => "Claude",
        }
    }
}

/// What a tool asks the window to do.
#[derive(Debug)]
pub enum WindowCommand {
    /// Draw a query's result, as if it had been run in the query panel.
    Show { query: String, outcome: QueryOutcome, graph: Box<ResultGraph>, from: Caller },
    /// Go back to the whole-database view.
    Overview,
    /// Ask the user to allow a query that changes data.
    ApproveWrite { query: String, from: Caller, reply: oneshot::Sender<bool> },
    /// Data was changed through a tool; the window should show the current state.
    DataChanged { from: Caller },
    /// Select a record, as a click on it does, and scroll it into view.
    /// Answers with where its card is drawn, or why it couldn't.
    Select { id: String, reply: oneshot::Sender<Result<serde_json::Value, String>> },
    /// Scroll the graph: `top`, `bottom`, or to a record's id.
    Scroll { to: String, reply: oneshot::Sender<Result<serde_json::Value, String>> },
}

/// What the window tells the tools: kept up to date by the window.
#[derive(Debug, Clone, Default)]
pub struct WindowState {
    /// The selected record or relation, as JSON (id, fields, connections).
    pub selection: Option<serde_json::Value>,
    /// Why the MCP server isn't running, if it stopped.
    pub server_error: Option<String>,
}

/// Everything the tools share with the window.
#[derive(Clone)]
pub struct Shared {
    /// The open database; replaced when the user switches in Settings.
    pub db: Arc<Mutex<Option<Database>>>,
    /// Where queries run: as the read-only viewer user, if one is set.
    pub queries: Arc<Mutex<Queries>>,
    /// Most records drawn for a result, and whether to connect them.
    pub limits: Arc<Mutex<(usize, bool)>>,
    pub window: Arc<Mutex<WindowState>>,
    pub to_window: mpsc::UnboundedSender<WindowCommand>,
}

impl Shared {
    pub fn new(to_window: mpsc::UnboundedSender<WindowCommand>) -> Shared {
        Shared {
            db: Arc::new(Mutex::new(None)),
            queries: Arc::new(Mutex::new(Queries::Main)),
            limits: Arc::new(Mutex::new((2000, false))),
            window: Arc::new(Mutex::new(WindowState::default())),
            to_window,
        }
    }

    fn database(&self) -> Result<Database, ToolError> {
        self.db
            .lock()
            .ok()
            .and_then(|db| db.clone())
            .ok_or_else(|| ToolError::Internal("the app has no database open".into()))
    }

    /// The connection to run a read on (the viewer's, if one is set), and
    /// whether the server enforces read-only on it.
    fn reader(&self) -> Result<(Database, bool), ToolError> {
        let main = self.database()?;
        let queries = self.queries.lock().map_err(|_| internal("queries lock"))?.clone();
        let db = queries.pick(&main).map_err(ToolError::Internal)?;
        Ok((db, queries.enforced()))
    }
}

/// What a tool sent back: text for Claude, and whether it is an error Claude
/// should read (such as a failed query or a declined write).
#[derive(Debug, Clone, PartialEq)]
pub struct ToolOutput {
    pub text: String,
    pub is_error: bool,
}

impl ToolOutput {
    fn ok(text: impl Into<String>) -> ToolOutput {
        ToolOutput { text: text.into(), is_error: false }
    }

    fn error(text: impl Into<String>) -> ToolOutput {
        ToolOutput { text: text.into(), is_error: true }
    }
}

/// A call that couldn't be served at all.
#[derive(Debug, Clone, PartialEq)]
pub enum ToolError {
    /// No such tool, or arguments it can't take.
    InvalidParams(String),
    /// Something on the app's side failed, such as no database being open.
    Internal(String),
}

impl std::fmt::Display for ToolError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ToolError::InvalidParams(m) | ToolError::Internal(m) => f.write_str(m),
        }
    }
}

fn internal(e: impl std::fmt::Display) -> ToolError {
    ToolError::Internal(e.to_string())
}

/// A tool's name, what it does, and the JSON Schema of its input.
#[derive(Debug, Clone)]
pub struct ToolSpec {
    pub name: &'static str,
    pub description: &'static str,
    pub input_schema: Arc<JsonObject>,
}

/// Tells Claude what the app is and how to use the tools. The MCP server
/// sends it as its instructions, and the chat puts it in its system prompt.
pub const INSTRUCTIONS: &str = "SurrealDB Explorer: a graph view of a SurrealDB database, open in a window \
    on the user's screen. Use get_schema first, query to explore, and show to draw results for the user. \
    Prefer starting queries from the specific records a question names and following relations with \
    arrows (->rel->table, <-rel<-table).";

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct QueryRequest {
    #[schemars(description = "SurrealQL to run. Several statements are fine, separated by semicolons.")]
    pub query: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ShowRequest {
    #[schemars(description = "Read-only SurrealQL whose result is drawn. Records it returns are \
        drawn; relations bring the records at both ends. To get path rows in the window's Table \
        view (like Neo4j), return one array per path: [record, relation, record, ...].")]
    pub query: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct SelectRequest {
    #[schemars(description = "The id of a record drawn in the window, e.g. created:abc or exercised:xyz; empty to clear the selection.")]
    pub id: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ScrollRequest {
    #[schemars(description = "Where to scroll the graph: \"top\", \"bottom\", or the id of a drawn record to bring into view.")]
    pub to: String,
}

/// A tool with no input.
fn no_input() -> Arc<JsonObject> {
    rmcp::handler::server::common::schema_for_empty_input()
}

/// Every tool, in the order they are offered.
pub fn specs() -> Vec<ToolSpec> {
    vec![
        ToolSpec {
            name: "get_schema",
            description: "Describe the open database: its tables, their fields, an example record \
                each, and which tables each relation table connects.",
            input_schema: no_input(),
        },
        ToolSpec {
            name: "query",
            description: "Run SurrealQL on the open database and return each statement's result \
                as JSON. Queries that change data (CREATE, UPDATE, DELETE, RELATE, DEFINE, ...) run only \
                after the user allows them in the app window. Don't use USE; the user picks the database \
                in the app.",
            input_schema: schema_for_type::<QueryRequest>(),
        },
        ToolSpec {
            name: "show",
            description: "Draw a read-only query's result in the app window, replacing the graph. \
                The result also appears in the window's query panel; a list of paths \
                ([record, relation, record, ...]) is shown as path rows. Returns what was drawn.",
            input_schema: schema_for_type::<ShowRequest>(),
        },
        ToolSpec {
            name: "get_selection",
            description: "What the user has selected in the app window: the record or relation's \
                id, its fields and its connections. Use it when the user refers to \"this\" or \"the \
                selected\" record.",
            input_schema: no_input(),
        },
        ToolSpec {
            name: "select_record",
            description: "Select a record in the app window, as clicking it does: it is \
                highlighted, scrolled into view, and its fields appear under Selected in the sidebar. \
                Returns the centre of its card in the graph canvas, in pixels.",
            input_schema: schema_for_type::<SelectRequest>(),
        },
        ToolSpec {
            name: "scroll_graph",
            description: "Scroll the graph in the app window to the top, to the bottom, or so \
                that a given record is in view. The Canton event graph view scrolls; in the standard \
                view only a record id is accepted, and the camera centres on it.",
            input_schema: schema_for_type::<ScrollRequest>(),
        },
        ToolSpec {
            name: "overview",
            description: "Go back to the overview of the whole database in the app window.",
            input_schema: no_input(),
        },
    ]
}

/// Runs the tool `name` with `arguments` (a JSON object, or null for none).
pub async fn call(
    shared: &Shared,
    caller: Caller,
    name: &str,
    arguments: serde_json::Value,
) -> Result<ToolOutput, ToolError> {
    match name {
        "get_schema" => get_schema(shared).await,
        "query" => query(shared, caller, parse::<QueryRequest>(arguments)?.query).await,
        "show" => show(shared, caller, parse::<ShowRequest>(arguments)?.query).await,
        "get_selection" => get_selection(shared),
        "select_record" => {
            let id = parse::<SelectRequest>(arguments)?.id;
            let (reply, answer) = oneshot::channel();
            window_request(shared, WindowCommand::Select { id, reply }, answer).await
        }
        "scroll_graph" => {
            let to = parse::<ScrollRequest>(arguments)?.to;
            let (reply, answer) = oneshot::channel();
            window_request(shared, WindowCommand::Scroll { to, reply }, answer).await
        }
        "overview" => {
            shared.to_window.send(WindowCommand::Overview).map_err(|_| internal("the window is closed"))?;
            Ok(ToolOutput::ok("The window shows the whole database again."))
        }
        other => Err(ToolError::InvalidParams(format!("there is no tool called {other}"))),
    }
}

fn parse<T: DeserializeOwned>(arguments: serde_json::Value) -> Result<T, ToolError> {
    let arguments = if arguments.is_null() { serde_json::json!({}) } else { arguments };
    serde_json::from_value(arguments).map_err(|e| ToolError::InvalidParams(format!("invalid arguments: {e}")))
}

async fn get_schema(shared: &Shared) -> Result<ToolOutput, ToolError> {
    let db = shared.database()?;
    Ok(ToolOutput::ok(describe(&db).await.map_err(internal)?))
}

async fn query(shared: &Shared, caller: Caller, query: String) -> Result<ToolOutput, ToolError> {
    refuse_use(&query)?;
    shared.database()?;
    let writes = !is_read_only(&query);
    if writes && !approved(shared, caller, &query).await {
        return Ok(ToolOutput::error("The user didn't allow this query to change data, so it didn't run."));
    }
    // Taken after the approval: the user may have switched databases while
    // deciding, and the write goes where they were looking when they allowed it.
    // An allowed write runs as the main user; everything else as the
    // viewer, so the server refuses a write the check above missed.
    let (db, enforced) = if writes { (shared.database()?, false) } else { shared.reader()? };
    let mut outcome = query::run(&db, query.clone()).await;
    if enforced {
        query::explain_refused_writes(&mut outcome, &query);
    }
    if writes {
        let _ = shared.to_window.send(WindowCommand::DataChanged { from: caller });
    }
    Ok(ToolOutput::ok(outcome_text(&outcome)))
}

async fn show(shared: &Shared, caller: Caller, query: String) -> Result<ToolOutput, ToolError> {
    refuse_use(&query)?;
    if !is_read_only(&query) {
        return Err(ToolError::InvalidParams(
            "show only runs read-only queries; use the query tool to change data".into(),
        ));
    }
    let (db, enforced) = shared.reader()?;
    let mut outcome = query::run(&db, query.clone()).await;
    if enforced {
        query::explain_refused_writes(&mut outcome, &query);
    }
    if let Err(e) = &outcome.statements {
        return Ok(ToolOutput::error(format!("The query failed: {e}")));
    }
    let (limit, connect) = *shared.limits.lock().map_err(|_| internal("limits lock"))?;
    let answer = query::record_ids(&outcome);
    let result = graph::load_result(&db, &answer, &[], limit, connect).await.map_err(internal)?;

    let summary = format!(
        "Drew {} records and {} relations in the window{}.\n\n{}",
        result.data.nodes.len(),
        result.data.edges.len(),
        if result.left_out > 0 {
            format!("; {} more weren't drawn because of the {limit}-record limit", result.left_out)
        } else {
            String::new()
        },
        outcome_text(&outcome)
    );
    shared
        .to_window
        .send(WindowCommand::Show { query, outcome, graph: Box::new(result), from: caller })
        .map_err(|_| internal("the window is closed"))?;
    Ok(ToolOutput::ok(summary))
}

fn get_selection(shared: &Shared) -> Result<ToolOutput, ToolError> {
    let selection = shared.window.lock().map_err(|_| internal("window lock"))?.selection.clone();
    Ok(ToolOutput::ok(match selection {
        Some(s) => serde_json::to_string_pretty(&s).unwrap_or_default(),
        None => "Nothing is selected in the app window.".to_string(),
    }))
}

/// Sends the window a command and waits for its answer.
async fn window_request(
    shared: &Shared,
    command: WindowCommand,
    answer: oneshot::Receiver<Result<serde_json::Value, String>>,
) -> Result<ToolOutput, ToolError> {
    shared.to_window.send(command).map_err(|_| internal("the window is closed"))?;
    match tokio::time::timeout(WINDOW_TIMEOUT, answer).await {
        Ok(Ok(Ok(v))) => Ok(ToolOutput::ok(v.to_string())),
        Ok(Ok(Err(e))) => Ok(ToolOutput::error(e)),
        _ => Err(internal("the window didn't answer")),
    }
}

/// Asks the user in the window; `false` if they decline or don't answer in time.
async fn approved(shared: &Shared, caller: Caller, query: &str) -> bool {
    let (reply, answer) = oneshot::channel();
    let command = WindowCommand::ApproveWrite { query: query.to_string(), from: caller, reply };
    if shared.to_window.send(command).is_err() {
        return false;
    }
    let allowed = matches!(tokio::time::timeout(APPROVAL_TIMEOUT, answer).await, Ok(Ok(true)));
    tracing::info!(allowed, from = caller.name(), "write requested through a tool");
    allowed
}

/// `USE` would switch the database under the app's feet.
fn refuse_use(query: &str) -> Result<(), ToolError> {
    let uses = query
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .any(|word| word.eq_ignore_ascii_case("USE"));
    if uses {
        return Err(ToolError::InvalidParams(
            "USE isn't allowed here; the user picks the namespace and database in the app's Settings".into(),
        ));
    }
    Ok(())
}

/// Each statement's result or error, as text for the conversation.
fn outcome_text(outcome: &QueryOutcome) -> String {
    let statements = match &outcome.statements {
        Err(e) => return format!("The query failed: {e}"),
        Ok(statements) => statements,
    };
    let mut text = outcome.note.as_ref().map(|n| format!("{n}\n\n")).unwrap_or_default();
    for (i, s) in statements.iter().enumerate() {
        match &s.result {
            Ok(v) => text.push_str(&format!(
                "Statement {} (ok):\n{}\n\n",
                i + 1,
                serde_json::to_string_pretty(v).unwrap_or_default()
            )),
            Err(e) => text.push_str(&format!("Statement {} (error): {e}\n\n", i + 1)),
        }
    }
    if text.chars().count() > MAX_RESULT_CHARS {
        let kept: String = text.chars().take(MAX_RESULT_CHARS).collect();
        return format!("{kept}\n… (cut; ask for fewer records, e.g. with LIMIT)");
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_tool_has_an_object_schema() {
        let specs = specs();
        let names: Vec<_> = specs.iter().map(|s| s.name).collect();
        assert_eq!(names, ["get_schema", "query", "show", "get_selection", "select_record", "scroll_graph", "overview"]);
        for spec in &specs {
            assert_eq!(spec.input_schema.get("type"), Some(&serde_json::json!("object")), "{}", spec.name);
        }
        let query = &specs[1].input_schema;
        assert_eq!(query["required"], serde_json::json!(["query"]));
    }

    #[test]
    fn use_is_refused_but_words_containing_it_are_not() {
        assert!(refuse_use("USE DB other; SELECT * FROM person;").is_err());
        assert!(refuse_use("SELECT * FROM user_profile WHERE used = true;").is_ok());
    }

    #[tokio::test]
    async fn unknown_tools_and_bad_arguments_are_invalid_params() {
        let (to_window, _window) = mpsc::unbounded_channel();
        let shared = Shared::new(to_window);
        let missing = call(&shared, Caller::Chat, "drop_everything", serde_json::Value::Null).await;
        assert!(matches!(missing, Err(ToolError::InvalidParams(_))));
        let bad = call(&shared, Caller::Chat, "query", serde_json::json!({"sql": "SELECT 1"})).await;
        assert!(matches!(bad, Err(ToolError::InvalidParams(_))));
    }
}

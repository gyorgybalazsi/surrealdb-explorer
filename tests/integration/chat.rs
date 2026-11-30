//! The chat's turn loop, against a stand-in for the Claude Messages API:
//! it asks for a tool, then answers, and the tools run on a real database.

use crate::common;

use std::sync::{Arc, Mutex};

use axum::Json;
use axum::extract::State;
use serde_json::{Value, json};
use surrealdb_explorer::chat::{ChatEvent, Claude, user_message};
use surrealdb_explorer::tools::{Shared, WindowCommand};
use surrealdb_explorer::{data, db};
use tokio::sync::mpsc;

/// The requests the stand-in received.
type Seen = Arc<Mutex<Vec<Value>>>;

/// Answers the first request with a `show` call, the second with text.
async fn messages(State(seen): State<Seen>, Json(body): Json<Value>) -> Json<Value> {
    let n = {
        let mut seen = seen.lock().unwrap();
        seen.push(body);
        seen.len()
    };
    Json(if n == 1 {
        json!({
            "model": "claude-opus-5-5",
            "stop_reason": "tool_use",
            "content": [
                { "type": "thinking", "thinking": "", "signature": "sig" },
                { "type": "text", "text": "Let me draw who Alice knows." },
                { "type": "tool_use", "id": "toolu_1", "name": "show",
                  "input": { "query": "SELECT * FROM person:alice->knows->person;" } }
            ],
            "usage": { "input_tokens": 10, "output_tokens": 5 }
        })
    } else {
        json!({
            "model": "claude-opus-5-5",
            "stop_reason": "end_turn",
            "content": [{ "type": "text", "text": "Alice knows two people; they're in the graph." }],
            "usage": { "input_tokens": 20, "output_tokens": 8 }
        })
    })
}

#[test]
fn a_turn_runs_the_tools_claude_asks_for() {
    let config = common::temp_database("chat");
    common::run(async move {
        let database = db::connect(&config).await.unwrap();
        data::load_sample_data(&database).await.unwrap();

        let (to_window, mut window) = mpsc::unbounded_channel();
        let shared = Shared::new(to_window);
        *shared.db.lock().unwrap() = Some(database.clone());
        let shown = Arc::new(Mutex::new(Vec::<String>::new()));
        {
            let shown = shown.clone();
            tokio::spawn(async move {
                while let Some(command) = window.recv().await {
                    if let WindowCommand::Show { query, .. } = command {
                        shown.lock().unwrap().push(query);
                    }
                }
            });
        }

        let seen: Seen = Arc::default();
        let app = axum::Router::new().route("/v1/messages", axum::routing::post(messages)).with_state(seen.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/v1/messages", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let claude = Claude::new(&url, "test-key".into(), "claude-opus-5-5", "medium");
        let (events, mut received) = mpsc::unbounded_channel();
        let history = vec![user_message("who does alice know?", "")];
        claude.turn(&shared, history, events).await;

        let mut got = Vec::new();
        while let Ok(event) = received.try_recv() {
            got.push(event);
        }
        assert!(matches!(&got[0], ChatEvent::Text(t) if t == "Let me draw who Alice knows."), "{got:?}");
        assert!(matches!(&got[1], ChatEvent::Step(s) if s.starts_with("Drew in the graph: SELECT")), "{got:?}");
        assert!(matches!(&got[2], ChatEvent::Text(t) if t.starts_with("Alice knows two people")), "{got:?}");
        let ChatEvent::Done(history) = &got[3] else { panic!("{got:?}") };
        // user, assistant (tool call), user (tool result), assistant (answer)
        assert_eq!(history.len(), 4);
        assert_eq!(shown.lock().unwrap().as_slice(), ["SELECT * FROM person:alice->knows->person;"]);

        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[0]["tools"].as_array().unwrap().len(), 7);
        // The second request carries the thinking block back unchanged, and the tool's result.
        let second = &seen[1]["messages"];
        assert_eq!(second[1]["content"][0]["signature"], "sig");
        let result = &second[2]["content"][0];
        assert_eq!(result["tool_use_id"], "toolu_1");
        assert_eq!(result["is_error"], false);
        assert!(result["content"].as_str().unwrap().starts_with("Drew "), "{result}");
    });
}

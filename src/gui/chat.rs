//! The chat beside the query editor: ask Claude in plain language. Claude
//! answers with the same tools Claude Code gets over MCP, so it can read
//! the schema, run queries, draw its answer in the graph (which also puts
//! the query in the editor) and read the selection.

use iced::widget::{Column, button, column, container, row, scrollable, space, text, text_input};
use iced::{Alignment, Element, Fill, Font, Task};
use serde_json::Value as Json;
use tokio::sync::mpsc;
use tracing::{info, warn};

use crate::canton::ellipsize;
use crate::chat::{self, ChatEvent, Claude};
use crate::gui::app::{App, Message};
use crate::gui::sidebar::{ERROR, MUTED, bold};

pub(super) const CHAT_SCROLL: &str = "chat";
pub(super) const CHAT_INPUT: &str = "chat-input";
/// The chat's width beside the query editor.
pub(super) const CHAT_WIDTH: f32 = 400.0;
/// The query panel grows to at least this height when the chat opens.
pub(super) const CHAT_PANEL_HEIGHT: f32 = 420.0;
/// Longer tool lines (a long query) are cut in the chat.
const STEP_CHARS: usize = 240;

/// A line in the chat.
#[derive(Debug, Clone)]
pub enum ChatLine {
    You(String),
    Claude(String),
    /// A tool Claude used, such as a query it ran.
    Step(String),
    Error(String),
}

/// The chat's state.
#[derive(Default)]
pub struct Chat {
    pub open: bool,
    pub input: String,
    pub lines: Vec<ChatLine>,
    /// The conversation as the Claude API reads it, after the last whole turn.
    history: Vec<Json>,
    /// Set up on the first question: reading the key may ask 1Password.
    claude: Option<Claude>,
    /// The turn running now, if any: its number and how to stop it.
    running: Option<(u64, tokio::task::AbortHandle)>,
    /// Waiting for the API key, with the conversation to send once it's there.
    connecting: Option<Vec<Json>>,
    /// Numbers turns, so events of a stopped one are dropped.
    turns: u64,
}

impl Chat {
    pub fn busy(&self) -> bool {
        self.running.is_some() || self.connecting.is_some()
    }
}

#[derive(Debug, Clone)]
pub enum ChatMsg {
    Toggle,
    Input(String),
    Send,
    /// The API key was read (or why not), for the conversation waiting.
    Connected(Result<Claude, String>),
    /// Something from the running turn (by its number).
    Event(u64, ChatEvent),
    Stop,
    /// Starts a new conversation.
    Clear,
}

impl App {
    pub(super) fn chat_update(&mut self, msg: ChatMsg) -> Task<Message> {
        match msg {
            ChatMsg::Toggle => {
                self.chat.open = !self.chat.open;
                if self.chat.open {
                    self.query_open = true;
                    self.panel_height = self.panel_height.max(CHAT_PANEL_HEIGHT.min(self.panel_height + self.canvas_size.height - crate::gui::query_panel::MIN_GRAPH_HEIGHT));
                    return iced::widget::operation::focus(CHAT_INPUT);
                }
            }
            ChatMsg::Input(text) => self.chat.input = text,
            ChatMsg::Send => {
                let question = self.chat.input.trim().to_string();
                if question.is_empty() || self.chat.busy() {
                    return Task::none();
                }
                self.chat.input.clear();
                self.chat.lines.push(ChatLine::You(question.clone()));
                let mut history = self.chat.history.clone();
                history.push(chat::user_message(&question, &self.query_text.text()));
                let scroll = iced::widget::operation::snap_to_end(CHAT_SCROLL);
                return match self.chat.claude.clone() {
                    Some(claude) => Task::batch([self.start_turn(claude, history), scroll]),
                    None => {
                        // Reading the key may wait for 1Password, so off the UI thread.
                        self.chat.connecting = Some(history);
                        let config = self.config.chat.clone();
                        let handle = self.runtime.spawn_blocking(move || Claude::connect(&config).map_err(|e| e.to_string()));
                        Task::batch([
                            Task::perform(async move { handle.await.map_err(|e| e.to_string()).and_then(|r| r) }, |r| {
                                Message::Chat(ChatMsg::Connected(r))
                            }),
                            scroll,
                        ])
                    }
                };
            }
            ChatMsg::Connected(result) => {
                // Kept even if the question was stopped meanwhile, so 1Password isn't asked again.
                let waiting = self.chat.connecting.take();
                match result {
                    Ok(claude) => {
                        info!(?claude, "connected the chat to Claude");
                        self.chat.claude = Some(claude.clone());
                        if let Some(history) = waiting {
                            return self.start_turn(claude, history);
                        }
                    }
                    Err(e) if waiting.is_some() => {
                        warn!(error = %e, "could not set up the chat");
                        self.chat.lines.push(ChatLine::Error(e));
                    }
                    Err(_) => {}
                }
            }
            ChatMsg::Event(turn, event) => {
                if self.chat.running.as_ref().map(|(n, _)| *n) != Some(turn) {
                    return Task::none();
                }
                match event {
                    ChatEvent::Text(text) => self.chat.lines.push(ChatLine::Claude(text)),
                    ChatEvent::Step(step) => self.chat.lines.push(ChatLine::Step(step)),
                    ChatEvent::Done(history) => {
                        self.chat.history = history;
                        self.chat.running = None;
                    }
                    ChatEvent::Failed(e) => {
                        warn!(error = %e, "a chat turn failed");
                        self.chat.lines.push(ChatLine::Error(e));
                        self.chat.running = None;
                    }
                }
                return iced::widget::operation::snap_to_end(CHAT_SCROLL);
            }
            ChatMsg::Stop => {
                if let Some((_, handle)) = self.chat.running.take() {
                    handle.abort();
                    self.chat.lines.push(ChatLine::Error("Stopped.".into()));
                }
                self.chat.connecting = None;
            }
            ChatMsg::Clear => {
                if !self.chat.busy() {
                    self.chat.lines.clear();
                    self.chat.history.clear();
                }
            }
        }
        Task::none()
    }

    /// Runs a turn on our runtime and feeds its events to the window.
    fn start_turn(&mut self, claude: Claude, history: Vec<Json>) -> Task<Message> {
        self.chat.turns += 1;
        let turn = self.chat.turns;
        let (events, mut received) = mpsc::unbounded_channel();
        let tools = self.tools.clone();
        let handle = self.runtime.spawn(async move { claude.turn(&tools, history, events).await });
        self.chat.running = Some((turn, handle.abort_handle()));
        let stream = iced::futures::stream::poll_fn(move |cx| received.poll_recv(cx));
        Task::run(stream, move |event| Message::Chat(ChatMsg::Event(turn, event)))
    }

    pub(super) fn chat_view(&self) -> Element<'_, Message> {
        let chat = &self.chat;
        let header = row![
            text("Ask Claude").size(13).font(bold()),
            space::horizontal(),
            button(text("New chat").size(12))
                .style(button::secondary)
                .on_press_maybe((!chat.lines.is_empty() && !chat.busy()).then_some(Message::Chat(ChatMsg::Clear))),
            button(text("✕").size(12)).style(button::text).on_press(Message::Chat(ChatMsg::Toggle)),
        ]
        .spacing(6)
        .align_y(Alignment::Center);

        let mut lines = Column::new().spacing(8).padding([4, 10]).width(Fill);
        if chat.lines.is_empty() {
            lines = lines.push(
                text(
                    "Ask about the data in plain language, e.g. \"Which parties exercised the most choices?\" \
                     Claude reads the schema, runs queries and draws its answer in the graph; the query lands \
                     in the editor. It can also see what you selected. Changes to data need your OK.",
                )
                .size(12)
                .color(MUTED),
            );
        }
        for line in &chat.lines {
            lines = lines.push(match line {
                ChatLine::You(t) => {
                    Element::from(column![text("You").size(11).font(bold()).color(MUTED), text(t).size(13)].spacing(2))
                }
                ChatLine::Claude(t) => column![text("Claude").size(11).font(bold()).color(MUTED), text(t).size(13)]
                    .spacing(2)
                    .into(),
                ChatLine::Step(t) => {
                    text(format!("· {}", ellipsize(t, STEP_CHARS))).size(11).font(Font::MONOSPACE).color(MUTED).into()
                }
                ChatLine::Error(t) => text(t).size(12).color(ERROR).into(),
            });
        }
        if chat.busy() {
            lines = lines.push(text(if chat.connecting.is_some() { "Getting the API key…" } else { "Working…" }).size(12).color(MUTED));
        }

        let input = text_input("Ask about the data…", &chat.input)
            .id(CHAT_INPUT)
            .on_input(|t| Message::Chat(ChatMsg::Input(t)))
            .on_submit(Message::Chat(ChatMsg::Send))
            .size(13);
        let action = if chat.busy() {
            button(text("Stop").size(13)).style(button::secondary).on_press(Message::Chat(ChatMsg::Stop))
        } else {
            button(text("Send").size(13))
                .style(button::primary)
                .on_press_maybe((!chat.input.trim().is_empty() && self.db.is_some()).then_some(Message::Chat(ChatMsg::Send)))
        };

        container(
            column![
                container(header).padding([2, 10]),
                scrollable(lines).id(CHAT_SCROLL).height(Fill),
                container(row![input, action].spacing(6).align_y(Alignment::Center)).padding([0, 10]),
            ]
            .spacing(6),
        )
        .width(CHAT_WIDTH)
        .height(Fill)
        .padding([4, 0])
        .into()
    }
}

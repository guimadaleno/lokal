//! The conversation: the messages so far, one turn at a time, and the copy
//! on disk that `lokal -r` resumes.

use std::fs;
use std::io::IsTerminal;
use std::path::Path;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::chat::{self, Event, Reply};
use crate::compact;
use crate::context::{self, CHARS_PER_TOKEN, is_object, kept_arguments};
use crate::image;
use crate::input::Input;
use crate::markdown::Markdown;
use crate::mcp::Mcp;
use crate::memory::{self, Note};
use crate::peers::Peers;
use crate::progress::{ToolProgress, speed, working_label};
use crate::server::{self, Server};
use crate::spinner::Spinner;
use crate::system::Facts;
use crate::tools::{self, Outcome};
use crate::{
    config, http, interrupt, judge, keys, layout, mode, prompt, queue, reasoning, screen, style,
    text, tty,
};

/// The project's notes go along with every request, so they get an eighth
/// of the context; this much when its size isn't known, an eighth of 32K.
const NOTES_SHARE: u64 = 8;
const NOTES_ROOM_UNKNOWN: usize = 4096 * CHARS_PER_TOKEN;
const STOPPED_RESULT: &str = "Stopped by the user.";
/// Ahead of what the person queued while the model worked, given to it
/// after its step (#3), as Claude Code does.
const SENT_WHILE_WORKING: &str =
    "[The user sent this while you were working. Take it into account as you go on.]";
const SKIPPED_AFTER_NO: &str = "Not run: the user declined an earlier step.";
/// Where an image the server failed on was, ahead of the server's words and `]`.
const IMAGE_LEFT_OUT: &str = "[Left out: the server failed with this image in the request.";
/// In the saved conversation, where an image the model looked at was.
const IMAGE_NOT_KEPT: &str =
    "[The image isn't kept in a saved conversation: read the file again to look at it.]";
const NO_ANSWER_RESULT: &str = "(No answer: the reply stopped before it began.)";
const ASK_AGAIN_NOTE: &str = "(From Lokal, not the user: your last reply ran out of room while \
    still reasoning, before any answer or step. Reason briefly this time, then answer or take the next step.)";
const CUT_SHORT_RESULT: &str = "Not run: your reply ran out of room before this step was complete. \
    Reason briefly this time, then take it again. A file too long for one reply goes in parts: \
    write_file with its start, then edit_file to add the rest.";
/// How long the answer's text may stop before it counts as done for now,
/// and the spinner comes back under it. Ollama sends a tool call whole once
/// it's written, and a file takes minutes: with the text still open, nothing
/// would show meanwhile. A model writing text sends pieces many times a
/// second.
const TEXT_PAUSE: Duration = Duration::from_millis(1500);

pub struct Conversation {
    pub server: Server,
    facts: Facts,
    /// What the last /recon found, for this session.
    recon: Vec<(&'static str, String)>,
    /// LOKAL.md and AGENTS.md as last read: at the start of each turn, and
    /// after /memory.
    notes: Vec<Note>,
    /// The last turn learned Ollama's context, for the warning when it's small.
    learned_context: bool,
    system: String,
    /// Everything after the system prompt, in the chat API's format.
    messages: Vec<Value>,
    /// Tokens in use after the last reply.
    tokens: Option<u64>,
    /// How long the model worked on the last turn, not counting commands
    /// running or the person deciding on an approval.
    model_time: Option<Duration>,
    /// Tokens a second the model generated on the last turn.
    speed: Option<u64>,
    /// `/reasoning`: the model's reasoning on screen, faint, for this
    /// session. Off until asked for.
    show_reasoning: bool,
    /// The person's other sessions, in a conversation at a terminal.
    peers: Option<Peers>,
    /// The MCP servers the person set up, in a conversation at a terminal.
    mcp: Option<Mcp>,
    /// The commands the person ran at the `>` since their last request,
    /// framed for the model: they go along with the next one.
    own: Vec<String>,
    /// The person's last requests, as they typed them, for auto's judge.
    asked: Vec<String>,
    /// The files written this turn, for auto's judge.
    written: Vec<String>,
    /// What the tools' definitions take in a request, in characters: the
    /// same all session.
    tools_size: usize,
}

enum Failure {
    Stopped,
    /// The server turned the request down, or never answered.
    Server(http::Failure),
}

/// What fills the context, part by part, in estimated tokens (`/context`).
pub struct ContextUse {
    /// The system prompt's parts, named.
    pub prompt: Vec<(&'static str, u64)>,
    /// Each tool the model is offered, by name.
    pub tools: Vec<(String, u64)>,
    /// The messages, and of them what the tools gave.
    pub conversation: u64,
    pub outputs: u64,
}

/// How `/compact` ended. Anything but `Done` leaves the conversation as it was.
pub enum Compacted {
    /// Nothing before the last turn to sum up.
    Nothing,
    /// The summary took the older messages' place: the request's size
    /// before and after, in tokens, and the summary.
    Done {
        before: u64,
        after: u64,
        summary: String,
    },
    Stopped,
    /// The server failed, or sent no summary: what it said, if anything.
    Failed(Option<String>),
}

/// How a turn ended.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Turn {
    /// The model answered.
    Answered,
    /// The person stopped the turn, or said no to a step.
    SteppedIn,
    /// No answer came: the server failed, or the reply ran out of room.
    Failed,
}

impl Conversation {
    pub fn new(server: Server, facts: Facts, peers: Option<Peers>, mcp: Option<Mcp>) -> Self {
        let tools_size = tools::definitions(peers.is_some(), server.vision == Some(true))
            .to_string()
            .len();
        let mut conversation = Conversation {
            server,
            facts,
            recon: Vec::new(),
            notes: Vec::new(),
            learned_context: false,
            system: String::new(),
            messages: Vec::new(),
            tokens: None,
            model_time: None,
            speed: None,
            show_reasoning: false,
            peers,
            mcp,
            own: Vec::new(),
            asked: Vec::new(),
            written: Vec::new(),
            tools_size,
        };
        conversation.notes = conversation.read_notes();
        conversation.refresh_system_prompt();
        conversation
    }

    pub fn scratch(&self) -> Option<&str> {
        self.facts.scratch.as_deref()
    }

    pub fn notes(&self) -> &[Note] {
        &self.notes
    }

    pub fn peers(&self) -> Option<&Peers> {
        self.peers.as_ref()
    }

    /// The system prompt as the next request sends it, the names of the
    /// tools that go with it, and what the two cost: what the model is told
    /// before the conversation.
    pub fn system_prompt(&self) -> (&str, Vec<String>, u64) {
        let names = self
            .tools()
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|tool| tool["function"]["name"].as_str().map(String::from))
            .collect();
        (&self.system, names, context::estimate(self.fixed(), &[]))
    }

    /// What fills the context now, part by part (`/context`).
    pub fn context_use(&self) -> ContextUse {
        let prompt = prompt::sections(
            &self.facts,
            self.peers.as_ref().map(Peers::name),
            &self.recon,
            self.server.context,
            &self.notes,
            config::read_user_md().as_deref(),
        )
        .into_iter()
        .map(|(name, text)| (name, context::tokens_in(&text)))
        .collect();
        let tools = self
            .tools()
            .as_array()
            .into_iter()
            .flatten()
            .map(|tool| {
                let name = tool["function"]["name"].as_str().unwrap_or("?").to_string();
                (name, context::tokens_in(&tool.to_string()))
            })
            .collect();
        let outputs: Vec<Value> = self
            .messages
            .iter()
            .filter(|message| message["role"] == "tool")
            .cloned()
            .collect();
        ContextUse {
            prompt,
            tools,
            conversation: context::estimate(0, &self.messages),
            outputs: context::estimate(0, &outputs),
        }
    }

    /// The next request as it would go to the server (`/context raw`).
    pub fn next_request(&self) -> Value {
        self.request_body()
    }

    /// Picks user.md up again after it changed.
    pub fn refresh_system_prompt(&mut self) {
        self.system = prompt::system_prompt(
            &self.facts,
            self.peers.as_ref().map(Peers::name),
            &self.recon,
            self.server.context,
            &self.notes,
            config::read_user_md().as_deref(),
        );
    }

    /// What /recon found goes along from the next request, in place of
    /// what it found before.
    pub fn set_recon(&mut self, rows: Vec<(&'static str, String)>) {
        self.recon = rows;
        self.refresh_system_prompt();
    }

    /// Reads the project's notes again; true when they changed, and the
    /// model gets the new ones from the next request.
    pub fn refresh_notes(&mut self) -> bool {
        let notes = self.read_notes();
        if notes == self.notes {
            return false;
        }
        self.notes = notes;
        self.refresh_system_prompt();
        true
    }

    fn read_notes(&self) -> Vec<Note> {
        let room = self.server.context.map_or(NOTES_ROOM_UNKNOWN, |context| {
            (context / NOTES_SHARE) as usize * CHARS_PER_TOKEN
        });
        memory::load(Path::new(&self.facts.cwd), room)
    }

    /// Turns the reasoning on screen on or off; true when it's on now.
    pub fn toggle_reasoning(&mut self) -> bool {
        self.show_reasoning = !self.show_reasoning;
        self.show_reasoning
    }

    /// Tokens in use after the last reply, once the server has said.
    pub fn tokens(&self) -> Option<u64> {
        self.tokens
    }

    /// `/compact`: the model sums up what came before the last turn, and
    /// the summary takes its place (`compact`). All or nothing: stopped or
    /// failed, the conversation stays as it was.
    pub fn compact(&mut self, focus: &str) -> Compacted {
        let kept_from = compact::kept_from(&self.messages);
        if kept_from == 0 {
            return Compacted::Nothing;
        }
        // A quarter of the context for the summary, the rest for what it
        // sums up; unknown, the whole transcript goes, and a summary's room.
        let most = self.server.context.map_or(4096, |context| context / 4);
        let room = self.server.context.map(|context| {
            (context - most) as usize * CHARS_PER_TOKEN - compact::PROMPT.len() - focus.len()
        });
        let body = compact::request(
            &self.server.model,
            &self.messages[..kept_from],
            room,
            focus,
            most,
        );
        interrupt::clear();
        let summary = match summarize(&self.server.address, body) {
            Ok(summary) => summary,
            Err(Failure::Stopped) => return Compacted::Stopped,
            Err(Failure::Server(failure)) => return Compacted::Failed(Some(failure.message())),
        };
        if summary.trim().is_empty() {
            return Compacted::Failed(None);
        }
        let before = self.estimated_tokens();
        self.messages
            .splice(..kept_from, compact::summary_messages(summary.trim()));
        let after = self.estimated_tokens();
        // The server counts again on the next reply; until then, the estimate.
        self.tokens = Some(after);
        self.save();
        Compacted::Done {
            before,
            after,
            summary: summary.trim().to_string(),
        }
    }

    pub fn clear(&mut self) {
        self.messages.clear();
        self.own.clear();
        self.asked.clear();
        self.tokens = None;
        self.model_time = None;
        self.speed = None;
    }

    /// `!command` at the `>`: the person's own command runs, and what it
    /// gave goes to the model with their next request, cut to the room left
    /// with what's already waiting to go.
    pub fn run_own(&mut self, command: &str) {
        let waiting: usize = self.own.iter().map(String::len).sum();
        let room = self
            .room_for_output()
            .map(|room| room.saturating_sub(waiting));
        if let Some(peers) = &self.peers {
            peers.set_busy(true);
        }
        if let Some(result) = tools::run_own(command, room) {
            let result = result.trim_end();
            self.own.push(context::own_command(command, result));
        }
        if let Some(peers) = &self.peers {
            peers.set_busy(false);
        }
    }

    /// The model's time on the last turn, how full the context is and how
    /// fast the model generated, like "38s · 12% · 24 tok/s"; each part once
    /// it's known.
    pub fn status(&self) -> Option<String> {
        let time = self.model_time.map(text::duration);
        let context = self
            .tokens
            .zip(self.server.context)
            .map(|(tokens, context)| format!("{}%", (tokens * 100 / context.max(1)).min(100)));
        let speed = self.speed.map(text::speed);
        let parts: Vec<String> = [time, context, speed].into_iter().flatten().collect();
        (!parts.is_empty()).then(|| parts.join(" · "))
    }

    /// Sends one request and works on it, tools and all, until the model
    /// answers, the person stops it, or something fails. `asked` is what the
    /// person typed, for auto's judge; None when the request is another
    /// session's mail, and then what the person's own commands gave waits
    /// for one of theirs.
    pub fn send(&mut self, request: &str, input: &mut Input, asked: Option<&str>) -> Turn {
        let on_mail = asked.is_none();
        // Keys typed between steps wait for the next one, unechoed (#3).
        let _quiet = tty::quiet();
        self.begin_turn(asked);
        let mut end = Turn::Answered;
        let turn_start = self.messages.len();
        let mut model_time = Duration::ZERO;
        let (mut generated, mut generating) = (0, Duration::ZERO);
        let mut asked_again = false;
        let mut left_out_images = false;
        let mut learned_context = false;
        // The MCP servers' tools join the first request, once the person
        // has seen what they tell the model: before the images, whose room
        // they take.
        if let Some(mcp) = &mut self.mcp
            && mcp.ready(input)
        {
            self.tools_size = self.tools().to_string().len();
        }
        // The images the person pasted, as their line still shows them, and
        // only those the context has room for: older outputs would make way
        // first for one that can't fit anyway.
        let images = asked.map(|line| input.images_in(line)).unwrap_or_default();
        let (images, left_out) = self.images_that_fit(images, request);
        // The model hears of one left out, or it may answer as if it saw it.
        let request = std::iter::once(request.to_string())
            .chain(left_out.into_iter().map(text::pasted_left_out))
            .collect::<Vec<_>>()
            .join("\n\n");
        let own = self.open_request(&request, on_mail, images);
        loop {
            self.free_context();
            let started = Instant::now();
            let reply = self.ask_model();
            model_time += started.elapsed();
            let reply = match reply {
                Ok(reply) => reply,
                Err(Failure::Stopped) => {
                    end = Turn::SteppedIn;
                    showln!("{}", style::gray(text::STOPPED));
                    // Otherwise the model takes the stopped request up again next turn.
                    self.messages
                        .push(json!({"role": "assistant", "content": STOPPED_RESULT}));
                    break;
                }
                Err(Failure::Server(failure)) => {
                    let refused = matches!(failure, http::Failure::Refused(_));
                    let message = failure.message();
                    layout::print_fitted(&message, style::red);
                    // An image the server turns down would fail every
                    // request after it: it gives way to a note saying why,
                    // and the model is asked again, once. Only a refusal:
                    // a server that never answered didn't see the image.
                    let note = format!("{IMAGE_LEFT_OUT} {message}]");
                    if refused
                        && !left_out_images
                        && context::leave_out_unseen_images(&mut self.messages, &note)
                    {
                        left_out_images = true;
                        layout::print_fitted(text::WITHOUT_THE_IMAGE, style::gray);
                        continue;
                    }
                    end = Turn::Failed;
                    self.take_back_request(turn_start, own);
                    break;
                }
            };
            learned_context |= self.learn_context();
            self.tokens = reply.tokens.or(self.tokens);
            // The first token starts the clock, so it isn't among those it times.
            generated += reply.generated.saturating_sub(1);
            generating += reply.generating;
            let ran_out = reply.finish.as_deref() == Some("length");
            if reply.content.is_empty() && reply.tool_calls.is_empty() {
                // Out of room before a word: once, ask again for less reasoning.
                // The reasoning isn't kept, so the second try starts with room.
                if ran_out && !asked_again {
                    asked_again = true;
                    layout::print_fitted(text::ASKING_AGAIN, style::gray);
                    self.messages
                        .push(json!({"role": "user", "content": ASK_AGAIN_NOTE}));
                    continue;
                }
                // Nothing came back: say why, rather than handing back the prompt in silence.
                let message = match (ran_out, self.server.context) {
                    (true, Some(context)) => text::ran_out_of_room(context),
                    (true, None) => text::RAN_OUT.to_string(),
                    _ => text::NO_ANSWER.to_string(),
                };
                end = Turn::Failed;
                layout::print_fitted(&message, style::red);
                // So the model doesn't take the unanswered request up again unasked.
                self.messages
                    .push(json!({"role": "assistant", "content": NO_ANSWER_RESULT}));
                break;
            }
            self.messages.push(assistant_message(&reply));
            // Out of room in the middle of a step: it isn't whole, so nothing
            // the reply asked for runs. Once, the model hears why and tries again.
            if ran_out
                && reply
                    .tool_calls
                    .iter()
                    .any(|call| !is_object(&call.arguments))
            {
                for call in &reply.tool_calls {
                    self.messages.push(
                        json!({"role": "tool", "tool_call_id": call.id, "content": CUT_SHORT_RESULT}),
                    );
                }
                if asked_again {
                    end = Turn::Failed;
                    layout::print_fitted(text::CUT_SHORT_AGAIN, style::red);
                    break;
                }
                asked_again = true;
                layout::print_fitted(text::CUT_SHORT, style::gray);
                continue;
            }
            if reply.tool_calls.is_empty() {
                break;
            }
            if !self.run_tools(&reply, input) {
                end = Turn::SteppedIn;
                break;
            }
            self.take_queued(input);
        }
        self.model_time = Some(model_time);
        self.speed = speed(generated, generating);
        // Between turns, so the system prompt never changes inside one.
        if learned_context {
            self.refresh_system_prompt();
            self.learned_context = true;
        }
        self.save();
        if let Some(peers) = &self.peers {
            peers.set_busy(false);
        }
        end
    }

    /// What the person queued while the model worked goes to it now, after
    /// its step, as the person's words (#3), and shows where it went in.
    /// Slash, `!` and `@` lines wait for the turn's end, where they work as
    /// typed at the `>`.
    fn take_queued(&mut self, input: &mut Input) {
        let Some((line, queued)) = queue::take_for_model() else {
            return;
        };
        input.show_queued(&line, queued);
        showln!();
        if let Some(peers) = &self.peers {
            peers.inbox().person_acted(Some(&line));
        }
        // Auto's judge weighs steps against what the person asked, this too.
        self.note_asked(&line);
        self.messages.push(json!({
            "role": "user",
            "content": format!("{SENT_WHILE_WORKING}\n\n{line}")
        }));
    }

    /// Keeps what the person asked, in their own words, for auto's judge to
    /// weigh steps against: the last few only.
    pub fn note_asked(&mut self, asked: &str) {
        self.asked.push(asked.to_string());
        let extra = self.asked.len().saturating_sub(judge::REQUESTS_KEPT);
        self.asked.drain(..extra);
    }

    /// What a turn starts with: the person's request kept for auto's judge,
    /// the other sessions told it's working, and anything the person should
    /// know before it acts.
    fn begin_turn(&mut self, asked: Option<&str>) {
        interrupt::clear();
        if let Some(asked) = asked {
            self.note_asked(asked);
        }
        self.written.clear();
        // Other sessions hear it's working: their mail waits for the turn to end.
        if let Some(peers) = &self.peers {
            peers.set_busy(true);
        }
        // Notes edited since the last turn count from this one on.
        if self.refresh_notes() {
            showln!("{}\n", style::gray(text::NOTES_CHANGED));
        }
    }

    /// Adds the request to the conversation, with what the person's own
    /// commands gave ahead of it and the `images` they pasted, and returns
    /// what the commands gave, to put back if the request is taken back. A
    /// turn mail started leaves that waiting.
    fn open_request(&mut self, request: &str, on_mail: bool, images: Vec<String>) -> Vec<String> {
        let own = if on_mail {
            Vec::new()
        } else {
            std::mem::take(&mut self.own)
        };
        // In the request's own message: some chat templates refuse two from
        // the user in a row.
        let content = own
            .iter()
            .map(String::as_str)
            .chain([request])
            .collect::<Vec<_>>()
            .join("\n\n");
        let content = if images.is_empty() {
            Value::from(content)
        } else {
            let mut parts = vec![json!({"type": "text", "text": content})];
            parts.extend(
                images
                    .into_iter()
                    .map(|url| json!({"type": "image_url", "image_url": {"url": url}})),
            );
            Value::Array(parts)
        };
        self.messages
            .push(json!({"role": "user", "content": content}));
        own
    }

    /// When nothing came of the request, it's taken back, so trying again
    /// won't send it twice; what the person's commands gave waits again,
    /// ahead of any that came since.
    fn take_back_request(&mut self, turn_start: usize, own: Vec<String>) {
        if self.messages.len() == turn_start + 1 {
            self.messages.pop();
            self.own.splice(0..0, own);
        }
    }

    /// Runs the tools the model asked for, each in the mode chosen when it
    /// starts. False when the turn ends here: the person stopped it or said
    /// no.
    fn run_tools(&mut self, reply: &Reply, input: &mut Input) -> bool {
        let mut stopped = false;
        let mut declined = false;
        for (index, call) in reply.tool_calls.iter().enumerate() {
            // Every call gets a result, even the ones skipped after a stop or a no.
            let result: Value = if stopped || interrupt::happened() {
                stopped = true;
                STOPPED_RESULT.into()
            } else if declined {
                SKIPPED_AFTER_NO.into()
            } else {
                // An even share of the room with the calls still to come, so
                // the first doesn't take it all; what a short output leaves
                // goes to the next.
                let calls_left = reply.tool_calls.len() - index;
                let room = self.room_for_output().map(|room| room / calls_left);
                let scratch = self.facts.scratch.as_deref().map(Path::new);
                // Auto chosen during the step before: its warning goes
                // ahead of this one, rather than inside it.
                mode::show_warning();
                let mode = mode::current();
                let case = judge::Case {
                    server: &self.server,
                    asked: &self.asked,
                    folder: &self.facts.cwd,
                    scratch: self.facts.scratch.as_deref(),
                    written: &self.written,
                };
                let peers = self.peers.as_ref();
                let servers = self.mcp.as_mut();
                // What the step shows stays for a redraw while its question is open.
                screen::pin();
                let outcome = tools::run(call, input, mode, &case, room, scratch, peers, servers);
                screen::unpin();
                // A blank line after each step, so its output doesn't run into what follows.
                showln!();
                match outcome {
                    Outcome::Done(result) => result.into(),
                    Outcome::Images { text, urls } => {
                        let mut parts = vec![json!({"type": "text", "text": text})];
                        parts
                            .extend(urls.into_iter().map(
                                |url| json!({"type": "image_url", "image_url": {"url": url}}),
                            ));
                        Value::Array(parts)
                    }
                    Outcome::Wrote { result, path } => {
                        self.written.push(path.display().to_string());
                        result.into()
                    }
                    Outcome::Declined(result) => {
                        declined = true;
                        result.into()
                    }
                    Outcome::Stopped => {
                        stopped = true;
                        STOPPED_RESULT.into()
                    }
                }
            };
            self.messages
                .push(json!({"role": "tool", "tool_call_id": call.id, "content": result}));
        }
        if stopped {
            showln!("{}", style::gray(text::STOPPED));
        }
        // A note `remember` added counts from the next request on.
        if reply.tool_calls.iter().any(|call| call.name == "remember") {
            self.refresh_system_prompt();
        }
        !stopped && !declined
    }

    /// Streams the model's reply to the screen: the spinner while it thinks
    /// or prepares a tool call, the answer as it's written.
    fn ask_model(&self) -> Result<Reply, Failure> {
        // Ctrl+C as a key too, and nothing typed echoed over the output.
        let _keys = keys::KeyWatch::start();
        let request = chat::start(&self.server.address, self.request_body());
        let mut spinner = Spinner::new();
        let mut mid_line = false;
        let started = Instant::now();
        // How much of the context the reply takes as it grows, and how fast
        // it's generated from its first piece on: a piece is about a token.
        // Reasoning in circles shows here before it fills the context.
        let prompt_tokens = self.estimated_tokens();
        let mut generated: u64 = 0;
        let mut first_piece: Option<Instant> = None;
        let mut last_piece = Instant::now();
        let label = |generated: u64,
                     first_piece: Option<Instant>,
                     last_piece: Instant,
                     writing: Option<&ToolProgress>|
         -> String {
            // Once the pieces stop, as while a server holds a tool call
            // back, only the time: a count that sits still and a speed
            // that falls say nothing true.
            let silent = first_piece.is_some() && last_piece.elapsed() >= TEXT_PAUSE;
            let used = self
                .server
                .context
                .map(|context| text::tokens_of(prompt_tokens + generated, context));
            let rate = first_piece
                .and_then(|first| speed(generated.saturating_sub(1), first.elapsed()))
                .map(text::speed);
            let progress: Vec<String> = [used, rate]
                .into_iter()
                .flatten()
                .filter(|_| !silent)
                .collect();
            working_label(
                started,
                writing,
                &progress,
                text::mode_name(mode::current()),
            )
        };
        let mut writing: Option<ToolProgress> = None;
        // The reasoning, when shown, sits in a small window that goes away.
        let mut reasoning = reasoning::Window::default();
        // Styled on a terminal only: piped, the answer stays as the model wrote it.
        let mut markdown = std::io::stdout().is_terminal().then(Markdown::new);
        // The text was ended by a pause, a blank line under it: the spinner
        // takes the row after.
        let mut paused = false;
        let mut last_text = Instant::now();
        // While a draft shows, the answer comes a line at a time with the
        // draft's row under it (#3); on a terminal only, as the styling.
        let on_screen = markdown.is_some() && style::enabled();
        let mut under = queue::UnderAnswer::default();
        loop {
            if interrupt::happened() {
                spinner.clear();
                reasoning.clear();
                if mid_line {
                    under.flush();
                    print_rest(&mut markdown);
                    screen::answer("\n");
                }
                return Err(Failure::Stopped);
            }
            // The width changed as the answer streams (#49): the screen comes
            // back at it, the answer's line as far as it got, the draft's row
            // under it. The spinner redraws it otherwise.
            if mid_line && screen::due() && screen::redraw() {
                under.after_redraw();
            }
            // Auto chosen while the model works: its warning shows now,
            // above the spinner, unless the answer is mid-line.
            if !mid_line && mode::warning_due() {
                spinner.clear();
                reasoning.clear();
                mode::show_warning();
                paused = false;
            }
            let event = request.next(Duration::from_millis(40));
            if matches!(
                event,
                Some(Event::Reasoning(_) | Event::Text(_) | Event::ToolCall { .. })
            ) {
                generated += 1;
                first_piece.get_or_insert_with(Instant::now);
                last_piece = Instant::now();
            }
            match event {
                None => {}
                Some(Event::Reasoning(text)) => {
                    if self.show_reasoning && !mid_line {
                        reasoning.push(&text);
                        reasoning.draw();
                        // The window redrew over the spinner's row: put the spinner back.
                        spinner.redraw(&label(
                            generated,
                            first_piece,
                            last_piece,
                            writing.as_ref(),
                        ));
                    }
                }
                Some(Event::Text(text)) => {
                    // Going on after a pause, on a row of its own: from its
                    // first word.
                    let text = if paused {
                        text.trim_start()
                    } else {
                        text.as_str()
                    };
                    if !text.is_empty() {
                        spinner.clear();
                        reasoning.clear();
                        let shown = match &mut markdown {
                            Some(markdown) => markdown.push(text),
                            None => text.to_string(),
                        };
                        if on_screen && under.active() {
                            under.push(&shown);
                        } else {
                            screen::answer(&shown);
                        }
                        mid_line = true;
                        paused = false;
                        last_text = Instant::now();
                    }
                }
                Some(Event::ToolCall { name, path, bytes }) => {
                    if !reasoning.is_empty() {
                        spinner.clear();
                        reasoning.clear();
                    }
                    if mid_line {
                        // End the text, then a blank line before the step.
                        under.flush();
                        print_rest(&mut markdown);
                        screen::answer("\n\n");
                        mid_line = false;
                    }
                    paused = false;
                    writing = Some(ToolProgress { name, path, bytes });
                }
                Some(Event::Done(result)) => {
                    spinner.clear();
                    reasoning.clear();
                    if mid_line {
                        under.flush();
                        print_rest(&mut markdown);
                        screen::answer("\n");
                    } else if paused {
                        // The answer ended in the pause: the blank line under
                        // it goes, so what follows sits where it always does.
                        show!("\x1b[1A");
                    }
                    return result.map_err(Failure::Server);
                }
            }
            // Text that stopped coming is done for now, with a blank line
            // under it as before a step, and the spinner shows again: what
            // the model does next may take minutes. Only on a terminal: a
            // piped answer stays as the model wrote it.
            if mid_line
                && markdown.is_some()
                && style::enabled()
                && last_text.elapsed() >= TEXT_PAUSE
            {
                under.flush();
                print_rest(&mut markdown);
                screen::answer("\n\n");
                mid_line = false;
                paused = true;
            }
            // A key typed while the answer streams shows under it.
            if mid_line {
                under.redraw();
            }
            // After every piece too, not only in a pause between them: hidden
            // reasoning or a file being written can stream with no pause for
            // seconds, and the spinner would freeze.
            if !mid_line && spinner.due() {
                spinner.tick_with(&label(generated, first_piece, last_piece, writing.as_ref()));
            }
            // A redraw of the screen took the reasoning window: it comes back
            // above the spinner.
            if reasoning.redrawn() {
                reasoning.draw_now();
                spinner.redraw(&label(generated, first_piece, last_piece, writing.as_ref()));
            }
        }
    }

    fn request_body(&self) -> Value {
        let mut messages = vec![json!({"role": "system", "content": self.system})];
        messages.extend(self.messages.iter().cloned());
        let mut body = json!({
            "model": self.server.model,
            "messages": messages,
            "tools": self.tools(),
            "stream": true,
            "stream_options": {"include_usage": true}
        });
        // At most half the context for one reply, so a model reasoning in
        // circles stops there rather than filling all of it. Half is still
        // room for a large file.
        if let Some(context) = self.server.context {
            body["max_tokens"] = json!(context / 2);
        }
        body
    }

    /// Near the end of the context, what the model has seen makes way
    /// (`context::free`).
    fn free_context(&mut self) {
        if let Some(context) = self.server.context {
            let fixed = self.fixed();
            context::free(&mut self.messages, fixed, context);
        }
    }

    /// How many characters the next tool output may take, when the context's
    /// size is known (`context::room_for_output`).
    fn room_for_output(&self) -> Option<usize> {
        let context = self.server.context?;
        Some(context::room_for_output(
            &self.messages,
            self.fixed(),
            context,
        ))
    }

    fn estimated_tokens(&self) -> u64 {
        context::estimate(self.fixed(), &self.messages)
    }

    /// The pasted images that fit the room left once the request's words are
    /// in, with what the person's own commands gave ahead of them, each
    /// counted by its pixels, and the numbers of those that don't. One left
    /// out says so, as a read does. Where the context's size isn't known, all
    /// go.
    fn images_that_fit(
        &self,
        images: Vec<(usize, String)>,
        request: &str,
    ) -> (Vec<String>, Vec<usize>) {
        let words = request.len() + self.own.iter().map(String::len).sum::<usize>();
        let mut room = self
            .room_for_output()
            .map(|room| (room.saturating_sub(words) / CHARS_PER_TOKEN) as u64);
        let (mut kept, mut left_out) = (Vec::new(), Vec::new());
        for (number, url) in images {
            let tokens = image::tokens_in_url(&url).unwrap_or(u64::MAX);
            match &mut room {
                Some(left) if tokens > *left => {
                    let line = text::pasted_no_room(number, tokens, *left);
                    layout::print_fitted(&line, style::gray);
                    left_out.push(number);
                }
                Some(left) => {
                    *left -= tokens;
                    kept.push(url);
                }
                None => kept.push(url),
            }
        }
        // Room to breathe before the answer.
        if !left_out.is_empty() {
            showln!();
        }
        (kept, left_out)
    }

    /// Ollama's context, read again after the session's first reply when the
    /// model's own num_ctx doesn't settle it: at the start the model wasn't
    /// loaded, or another client had loaded it with options of its own, and
    /// a request without them loads it as Lokal's requests find it. True
    /// when it changed. The notes are cut to the new room at once, silently,
    /// unless they changed meanwhile, which the next turn says.
    fn learn_context(&mut self) -> bool {
        if self.server.context_settled {
            return false;
        }
        self.server.context_settled = true;
        let context = server::loaded_context(&self.server);
        if context.is_none() || context == self.server.context {
            return false;
        }
        let notes_unchanged = self.read_notes() == self.notes;
        self.server.context = context;
        if notes_unchanged {
            self.notes = self.read_notes();
        }
        true
    }

    /// Whether the last turn learned the context, once.
    pub fn take_learned_context(&mut self) -> bool {
        std::mem::take(&mut self.learned_context)
    }

    /// The tools this session offers the model: Lokal's, then the MCP
    /// servers' once the person has seen them.
    fn tools(&self) -> Value {
        let mut tools = tools::definitions(self.peers.is_some(), self.server.vision == Some(true));
        if let (Some(mcp), Some(list)) = (&self.mcp, tools.as_array_mut()) {
            list.extend(mcp.definitions().cloned());
        }
        tools
    }

    pub fn mcp(&self) -> Option<&Mcp> {
        self.mcp.as_ref()
    }

    /// What every request carries besides the messages, in characters: the
    /// system prompt and the tools.
    fn fixed(&self) -> usize {
        self.system.len() + self.tools_size
    }

    fn save(&self) {
        if self.messages.is_empty() {
            return;
        }
        let path = config::last_conversation_path();
        let messages: Vec<Value> = self.messages.iter().map(kept).collect();
        let saved = json!({"messages": messages, "tokens": self.tokens});
        if let Err(error) = config::write(&path, &saved.to_string()) {
            showln!(
                "{}",
                style::red(&text::cant_save(&config::shown(&path), &error.to_string()))
            );
        }
    }

    /// Loads the last conversation. False if there's none.
    pub fn resume(&mut self) -> bool {
        let saved = fs::read_to_string(config::last_conversation_path()).unwrap_or_default();
        let Ok(saved) = serde_json::from_str::<Value>(&saved) else {
            return false;
        };
        let Some(messages) = saved["messages"]
            .as_array()
            .filter(|messages| !messages.is_empty())
        else {
            return false;
        };
        self.messages = messages.clone();
        context::mend_arguments(&mut self.messages);
        self.tokens = saved["tokens"].as_u64();
        true
    }
}

/// A message as the saved conversation keeps it: an image gives way to a
/// line saying so, or one screenshot would add megabytes to the file.
fn kept(message: &Value) -> Value {
    let mut kept = message.clone();
    if context::image_urls(message).next().is_some() {
        // One the person pasted is gone with the session; a file read is there to read again.
        let note = if message["role"] == "user" {
            text::PASTED_NOT_KEPT
        } else {
            IMAGE_NOT_KEPT
        };
        kept["content"] = context::without_images(message, note).into();
    }
    kept
}

/// What the Markdown styling still holds, with every style closed.
/// The summary `/compact` asked for, with the spinner meanwhile; Esc or
/// Ctrl+C stops it.
fn summarize(address: &str, body: Value) -> Result<String, Failure> {
    let _keys = keys::KeyWatch::start();
    let request = chat::start(address, body);
    let mut spinner = Spinner::new();
    let started = Instant::now();
    let mut pieces: u64 = 0;
    loop {
        if interrupt::happened() {
            spinner.clear();
            return Err(Failure::Stopped);
        }
        match request.next(Duration::from_millis(40)) {
            Some(Event::Done(result)) => {
                spinner.clear();
                return result.map(|reply| reply.content).map_err(Failure::Server);
            }
            Some(Event::Text(_) | Event::Reasoning(_)) => pieces += 1,
            _ => {}
        }
        if spinner.due() {
            let label = text::compacting(started.elapsed(), pieces);
            spinner.tick_with(&format!(" {}", style::pulse_faint(&label, started)));
        }
    }
}

fn print_rest(markdown: &mut Option<Markdown>) {
    if let Some(markdown) = markdown {
        screen::answer(&markdown.finish());
    }
}

fn assistant_message(reply: &Reply) -> Value {
    let mut message = json!({"role": "assistant", "content": reply.content});
    if !reply.tool_calls.is_empty() {
        let calls: Vec<Value> = reply
            .tool_calls
            .iter()
            .map(|call| {
                json!({
                    "id": call.id,
                    "type": "function",
                    "function": {"name": call.name, "arguments": kept_arguments(&call.arguments)}
                })
            })
            .collect();
        message["tool_calls"] = Value::Array(calls);
    }
    message
}

#[cfg(test)]
mod tests {
    use super::*;

    fn conversation(context: u64) -> Conversation {
        Conversation {
            server: Server {
                address: String::new(),
                model: String::new(),
                context: Some(context),
                max_context: None,
                vision: None,
                kind: crate::server::Kind::Other,
                context_settled: true,
                pinned: false,
            },
            facts: Facts {
                os: String::new(),
                wsl: false,
                user: String::new(),
                home: String::new(),
                cwd: String::new(),
                windows_folders: Vec::new(),
                scratch: None,
                today: None,
                zone: None,
            },
            recon: Vec::new(),
            notes: Vec::new(),
            learned_context: false,
            system: String::new(),
            messages: vec![json!({"role": "user", "content": "read it"})],
            tokens: None,
            model_time: None,
            speed: None,
            show_reasoning: false,
            peers: None,
            mcp: None,
            own: Vec::new(),
            asked: Vec::new(),
            written: Vec::new(),
            tools_size: tools::definitions(false, false).to_string().len(),
        }
    }

    #[test]
    fn arguments_cut_short_are_kept_as_an_empty_object() {
        let call = |id: &str, arguments: &str| chat::ToolCall {
            id: id.into(),
            name: "write_file".into(),
            arguments: arguments.into(),
        };
        let reply = Reply {
            tool_calls: vec![
                call("1", r#"{"path": "a.txt", "content": "unfini"#),
                call("2", r#"{"path": "b.txt", "content": "whole"}"#),
            ],
            ..Reply::default()
        };
        let message = assistant_message(&reply);
        assert_eq!(message["tool_calls"][0]["function"]["arguments"], "{}");
        assert_eq!(
            message["tool_calls"][1]["function"]["arguments"],
            r#"{"path": "b.txt", "content": "whole"}"#
        );
    }

    #[test]
    fn room_for_output_is_unknown_without_the_context() {
        let mut conversation = conversation(8192);
        conversation.server.context = None;
        assert_eq!(conversation.room_for_output(), None);
    }

    #[test]
    fn a_request_taken_back_leaves_the_persons_commands_waiting() {
        let mut conversation = conversation(8192);
        conversation.own = vec!["ran ls".to_string()];
        let before = conversation.messages.clone();
        // The person's request carries them, and puts them back.
        let start = conversation.messages.len();
        let own = conversation.open_request("why?", false, Vec::new());
        assert!(conversation.own.is_empty());
        assert_eq!(conversation.messages[start]["content"], "ran ls\n\nwhy?");
        conversation.take_back_request(start, own);
        assert_eq!(conversation.own, ["ran ls"]);
        assert_eq!(conversation.messages, before);
        // Mail leaves them waiting, and taken back, still there.
        let own = conversation.open_request("from a session", true, Vec::new());
        assert_eq!(conversation.messages[start]["content"], "from a session");
        conversation.take_back_request(start, own);
        assert_eq!(conversation.own, ["ran ls"]);
        assert_eq!(conversation.messages, before);
    }

    #[test]
    fn status_has_each_part_once_known() {
        let mut conversation = conversation(8192);
        assert_eq!(conversation.status(), None);
        conversation.speed = Some(24);
        assert_eq!(conversation.status().as_deref(), Some("24 tok/s"));
        conversation.model_time = Some(Duration::from_secs(38));
        conversation.tokens = Some(1000);
        assert_eq!(
            conversation.status().as_deref(),
            Some("38s · 12% · 24 tok/s")
        );
    }

    #[test]
    fn the_saved_conversation_keeps_a_line_in_an_images_place() {
        let message = json!({"role": "tool", "tool_call_id": "7", "content": [
            {"type": "text", "text": "shot.png: a 640×480 PNG image."},
            {"type": "image_url", "image_url": {"url": "data:image/png;base64,iVBORw0KGgo="}}
        ]});
        assert_eq!(
            kept(&message),
            json!({"role": "tool", "tool_call_id": "7",
                   "content": format!("shot.png: a 640×480 PNG image.\n{IMAGE_NOT_KEPT}")})
        );
        let text = json!({"role": "tool", "tool_call_id": "8", "content": "plain"});
        assert_eq!(kept(&text), text);
        let pasted = json!({"role": "user", "content": [
            {"type": "text", "text": "this [Image #1]"},
            {"type": "image_url", "image_url": {"url": "data:image/png;base64,iVBORw0KGgo="}}
        ]});
        assert_eq!(
            kept(&pasted)["content"],
            format!("this [Image #1]\n{}", text::PASTED_NOT_KEPT)
        );
    }

    #[test]
    fn a_pasted_image_that_doesnt_fit_the_room_is_left_out() {
        let conversation = conversation(8192);
        let small = image::data_url(image::Kind::Png, &image::png_start(64, 64));
        let big = image::data_url(image::Kind::Png, &image::png_start(3840, 2160));
        let kept = conversation.images_that_fit(vec![(1, small.clone()), (2, big)], "look");
        assert_eq!(kept, (vec![small], vec![2]));
    }

    #[test]
    fn what_goes_with_a_pasted_image_counts_against_its_room() {
        let mut conversation = conversation(8192);
        let image = image::data_url(image::Kind::Png, &image::png_start(1500, 1500));
        let images = vec![(1, image.clone())];
        let fits = conversation.images_that_fit(images.clone(), "look");
        assert_eq!(fits, (vec![image], vec![]));
        // A command's output waiting to go with the request, and long words.
        conversation.own.push("1\n".repeat(8000));
        let left_out = (vec![], vec![1]);
        assert_eq!(
            conversation.images_that_fit(images.clone(), "look"),
            left_out
        );
        conversation.own.clear();
        let request = "word ".repeat(3200);
        assert_eq!(conversation.images_that_fit(images, &request), left_out);
    }
}

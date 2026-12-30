//! A prepared chat. No session state or transport credentials cross this boundary.
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub fn ready(cuda: bool) -> &'static [u8] {
    if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        concat!("llama/4 ", env!("CARGO_PKG_VERSION"), " metal\n").as_bytes()
    } else if cuda {
        concat!("llama/4 ", env!("CARGO_PKG_VERSION"), " cuda\n").as_bytes()
    } else {
        concat!("llama/4 ", env!("CARGO_PKG_VERSION"), " cpu\n").as_bytes()
    }
}
pub const MAX_PROMPT: usize = 2 << 20;
pub const PROBE_MEMORY: u64 = 1 << 30;
pub const PROBE_READY: &[u8] = b"gguf/1 ready\n";
pub const PROBE_INVALID: &[u8] = b"gguf/1 invalid\n";

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Prompt {
    pub messages: Vec<Value>,
    /// Function definitions and choices have the same shape as session.update.
    pub tools: Vec<Value>,
    pub tool_choice: Value,
    /// Exact shared budget for the rendered prompt and its completion.
    pub context_tokens: u32,
    pub max_tokens: u32,
    pub temperature: f32,
    pub top_p: f32,
}

impl Prompt {
    pub(crate) fn fits(&self, input_tokens: usize) -> bool {
        input_tokens <= self.context_tokens.saturating_sub(self.max_tokens) as usize
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub enum Finish<Call = Value> {
    Stop,
    Length,
    Calls(Vec<Call>),
    Cancelled,
    Invalid,
}

// The model gives each parameter as unquoted text. Only Runtime applies
// the application's schema and constructs the final function calls.
pub type Decoded = Finish<(String, Value)>;

#[derive(Serialize, Deserialize)]
pub enum Output {
    Count(usize),
    ContextLimit,
    Text(String),
    Done(Decoded),
}

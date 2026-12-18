//! Everything the engine sends out: the URL guard, signing, at-rest secret
//! encryption, and the pinned HTTP POST.

pub mod guard;
pub mod http;
pub mod secrets;
pub mod sign;

pub use guard::{Guard, Refusal, Resolve};
pub use secrets::SecretBox;

/// The guard and sealing key the engine gives every outbound sender.
#[derive(Clone)]
pub struct Outbound {
    pub guard: Guard,
    pub secrets: SecretBox,
}

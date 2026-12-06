pub mod auth;
pub mod chats;
pub mod client;
mod ffi;
pub mod messages;

pub use auth::{Auth, AuthStep};
pub use chats::{ChatProfile, ChatSummary, Chats, ProfileChatItem, ProfileMediaItem};
pub use client::{TdClient, TdError};
pub use messages::{MediaKind, Message, Messages};

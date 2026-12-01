//! Hand-written subset of Mozc's protobuf definitions.
//!
//! Wire numbers are taken from `src/protocol/commands.proto`,
//! `src/protocol/candidate_window.proto` and `src/ipc/ipc.proto`. Only the
//! fields needed by the input method are declared; unknown fields are ignored
//! on decode and preserved by `prost` during a decode/encode round trip.
//!
//! Some constants document the upstream protobuf but are not used by reji yet.
#![allow(dead_code)]

pub mod input_type {
    pub const NONE: i32 = 0;
    pub const CREATE_SESSION: i32 = 1;
    pub const SEND_KEY: i32 = 3;
    pub const SEND_COMMAND: i32 = 5;
}

pub mod special_key {
    pub const NO_SPECIALKEY: i32 = 0;
    pub const SPACE: i32 = 4;
    pub const ENTER: i32 = 5;
    pub const LEFT: i32 = 6;
    pub const RIGHT: i32 = 7;
    pub const UP: i32 = 8;
    pub const DOWN: i32 = 9;
    pub const ESCAPE: i32 = 10;
    pub const BACKSPACE: i32 = 12;
    pub const TAB: i32 = 18;
}

pub mod modifier_key {
    pub const SHIFT: i32 = 4;
}

pub mod session_command_type {
    pub const NONE: i32 = 0;
    pub const REVERT: i32 = 1;
    pub const SUBMIT: i32 = 2;
    pub const TURN_ON_IME: i32 = 22;
}

pub mod composition_mode {
    pub const DIRECT: i32 = 0;
    pub const HIRAGANA: i32 = 1;
    pub const FULL_KATAKANA: i32 = 2;
    pub const HALF_ASCII: i32 = 3;
    pub const FULL_ASCII: i32 = 4;
    pub const HALF_KATAKANA: i32 = 5;
}

#[derive(Clone, PartialEq, ::prost::Message)]
pub struct Command {
    #[prost(message, required, tag = "1")]
    pub input: Input,
    #[prost(message, optional, tag = "2")]
    pub output: Option<Output>,
}

#[derive(Clone, PartialEq, ::prost::Message)]
pub struct Input {
    #[prost(int32, required, tag = "1")]
    pub command_type: i32,
    #[prost(uint64, optional, tag = "2")]
    pub id: Option<u64>,
    #[prost(message, optional, tag = "3")]
    pub key: Option<KeyEvent>,
    #[prost(message, optional, tag = "4")]
    pub command: Option<SessionCommand>,
}

#[derive(Clone, PartialEq, ::prost::Message)]
pub struct KeyEvent {
    #[prost(uint32, optional, tag = "1")]
    pub key_code: Option<u32>,
    #[prost(int32, optional, tag = "3")]
    pub special_key: Option<i32>,
    #[prost(int32, repeated, packed = "false", tag = "4")]
    pub modifier_keys: Vec<i32>,
    #[prost(bool, optional, tag = "9")]
    pub activated: Option<bool>,
}

#[derive(Clone, PartialEq, ::prost::Message)]
pub struct SessionCommand {
    #[prost(int32, required, tag = "1")]
    pub command_type: i32,
    #[prost(int32, optional, tag = "3")]
    pub composition_mode: Option<i32>,
}

#[derive(Clone, PartialEq, ::prost::Message)]
pub struct Output {
    #[prost(uint64, optional, tag = "1")]
    pub id: Option<u64>,
    /// Deprecated upstream field; kept as a fallback when `status` is absent.
    #[prost(int32, optional, tag = "2")]
    pub mode: Option<i32>,
    #[prost(bool, optional, tag = "3")]
    pub consumed: Option<bool>,
    #[prost(message, optional, tag = "4")]
    pub result: Option<Result>,
    #[prost(message, optional, tag = "5")]
    pub preedit: Option<Preedit>,
    #[prost(message, optional, tag = "6")]
    pub candidate_window: Option<CandidateWindow>,
    /// Current IME status; `status.mode` is the authoritative composition mode.
    #[prost(message, optional, tag = "13")]
    pub status: Option<Status>,
}

#[derive(Clone, PartialEq, ::prost::Message)]
pub struct Status {
    #[prost(bool, optional, tag = "1")]
    pub activated: Option<bool>,
    #[prost(int32, optional, tag = "2")]
    pub mode: Option<i32>,
    #[prost(int32, optional, tag = "3")]
    pub comeback_mode: Option<i32>,
}

#[derive(Clone, PartialEq, ::prost::Message)]
pub struct Result {
    #[prost(int32, required, tag = "1")]
    pub result_type: i32,
    #[prost(string, required, tag = "2")]
    pub value: String,
}

#[derive(Clone, PartialEq, ::prost::Message)]
pub struct Preedit {
    #[prost(uint32, required, tag = "1")]
    pub cursor: u32,
    #[prost(group, repeated, tag = "2")]
    pub segments: Vec<preedit::Segment>,
}

pub mod preedit {
    pub mod annotation {
        pub const NONE: i32 = 0;
        pub const UNDERLINE: i32 = 1;
        pub const HIGHLIGHT: i32 = 2;
    }

    #[derive(Clone, PartialEq, ::prost::Message)]
    pub struct Segment {
        #[prost(int32, required, tag = "3")]
        pub annotation: i32,
        #[prost(string, required, tag = "4")]
        pub value: String,
        #[prost(uint32, required, tag = "5")]
        pub value_length: u32,
    }
}

#[derive(Clone, PartialEq, ::prost::Message)]
pub struct CandidateWindow {
    #[prost(uint32, optional, tag = "1")]
    pub focused_index: Option<u32>,
    #[prost(uint32, required, tag = "2")]
    pub size: u32,
    #[prost(group, repeated, tag = "3")]
    pub candidates: Vec<candidate_window::Candidate>,
    #[prost(uint32, required, tag = "6")]
    pub position: u32,
}

pub mod candidate_window {
    #[derive(Clone, PartialEq, ::prost::Message)]
    pub struct Candidate {
        #[prost(uint32, required, tag = "4")]
        pub index: u32,
        #[prost(string, required, tag = "5")]
        pub value: String,
        #[prost(int32, optional, tag = "9")]
        pub id: Option<i32>,
    }
}

#[derive(Clone, PartialEq, ::prost::Message)]
pub struct IpcPathInfo {
    #[prost(string, optional, tag = "1")]
    pub key: Option<String>,
    #[prost(uint32, optional, tag = "2")]
    pub process_id: Option<u32>,
    #[prost(uint32, optional, tag = "3")]
    pub thread_id: Option<u32>,
    #[prost(uint32, optional, tag = "4")]
    pub protocol_version: Option<u32>,
    #[prost(string, optional, tag = "5")]
    pub product_version: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use prost::Message;

    #[test]
    fn command_wire_format_matches_mozc() {
        let command = Command {
            input: Input {
                command_type: input_type::SEND_KEY,
                id: Some(42),
                key: Some(KeyEvent {
                    key_code: Some(b'a' as u32),
                    special_key: None,
                    modifier_keys: vec![modifier_key::SHIFT],
                    activated: Some(true),
                }),
                command: None,
            },
            output: None,
        };
        let bytes = command.encode_to_vec();

        // Input is field 1 (LEN) with a 12-byte body, SEND_KEY is enum value
        // 3; id is field 2, key is field 3, activated is KeyEvent field 9.
        assert!(bytes.windows(2).any(|w| w == [0x0a, 0x0c]));
        // proto2 repeated enums are not packed: tag 4 is a plain varint.
        assert!(bytes.windows(2).any(|w| w == [0x20, 0x04]));
        assert!(bytes.windows(2).any(|w| w == [0x08, 0x03]));
        assert!(bytes.windows(2).any(|w| w == [0x10, 0x2a]));
        assert!(bytes.contains(&0x1a));
        assert!(bytes.windows(2).any(|w| w == [0x48, 0x01]));

        let decoded = Command::decode(bytes.as_slice()).expect("valid Command");
        assert_eq!(decoded, command);
    }

    #[test]
    fn output_with_preedit_groups_decodes() {
        // Output.preedit (field 5) -> Preedit.cursor (field 1) and two
        // repeated Segment groups (field 2, wire type 3 / start group).
        let segment = |value: &str| preedit::Segment {
            annotation: preedit::annotation::UNDERLINE,
            value: value.to_string(),
            value_length: value.chars().count() as u32,
        };
        let output = Output {
            id: None,
            mode: None,
            consumed: Some(true),
            result: None,
            preedit: Some(Preedit {
                cursor: 2,
                segments: vec![segment("あ"), segment("い")],
            }),
            candidate_window: None,
            status: None,
        };
        let bytes = output.encode_to_vec();
        let decoded = Output::decode(bytes.as_slice()).expect("valid Output");

        assert_eq!(decoded, output);
        let preedit = decoded.preedit.expect("preedit");
        assert_eq!(preedit.cursor, 2);
        assert_eq!(
            preedit
                .segments
                .iter()
                .map(|s| s.value.as_str())
                .collect::<Vec<_>>(),
            vec!["あ", "い"]
        );
    }
}

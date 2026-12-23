//! The part of `proto/idb.proto` (Meta, MIT: `LICENSE-idb`) that is used, written by hand: `describe`,
//! `video_stream` and `hid`. Field numbers are those of the file.

pub(crate) const DESCRIBE: &str = "/idb.CompanionService/describe";
pub(crate) const VIDEO_STREAM: &str = "/idb.CompanionService/video_stream";
pub(crate) const HID: &str = "/idb.CompanionService/hid";

#[derive(Clone, PartialEq, prost::Message)]
pub(crate) struct DescribeRequest {
    #[prost(bool, tag = "1")]
    pub fetch_diagnostics: bool,
}

#[derive(Clone, PartialEq, prost::Message)]
pub(crate) struct DescribeResponse {
    #[prost(message, optional, tag = "1")]
    pub target_description: Option<TargetDescription>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub(crate) struct TargetDescription {
    #[prost(message, optional, tag = "3")]
    pub screen_dimensions: Option<ScreenDimensions>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub(crate) struct ScreenDimensions {
    #[prost(uint64, tag = "4")]
    pub width_points: u64,
    #[prost(uint64, tag = "5")]
    pub height_points: u64,
}

#[derive(Clone, PartialEq, prost::Message)]
pub(crate) struct VideoStreamRequest {
    /// `control` is a oneof; only its `start` is ever sent.
    #[prost(message, optional, tag = "1")]
    pub start: Option<VideoStart>,
}

pub(crate) const FORMAT_MINICAP: i32 = 3;

#[derive(Clone, PartialEq, prost::Message)]
pub(crate) struct VideoStart {
    #[prost(uint64, tag = "2")]
    pub fps: u64,
    #[prost(int32, tag = "3")]
    pub format: i32,
    #[prost(double, tag = "4")]
    pub compression_quality: f64,
    #[prost(double, tag = "5")]
    pub scale_factor: f64,
}

#[derive(Clone, PartialEq, prost::Message)]
pub(crate) struct VideoStreamResponse {
    #[prost(oneof = "VideoOutput", tags = "1, 2")]
    pub output: Option<VideoOutput>,
}

#[derive(Clone, PartialEq, prost::Oneof)]
pub(crate) enum VideoOutput {
    #[prost(bytes, tag = "1")]
    Log(Vec<u8>),
    #[prost(message, tag = "2")]
    Payload(Payload),
}

#[derive(Clone, PartialEq, prost::Message)]
pub(crate) struct Payload {
    /// The `data` case of the oneof `source`.
    #[prost(bytes = "bytes", tag = "2")]
    pub data: bytes::Bytes,
}

#[derive(Clone, Copy, PartialEq, prost::Message)]
pub(crate) struct Point {
    #[prost(double, tag = "1")]
    pub x: f64,
    #[prost(double, tag = "2")]
    pub y: f64,
}

#[derive(Clone, PartialEq, prost::Message)]
pub(crate) struct HidEvent {
    #[prost(oneof = "Event", tags = "1, 2")]
    pub event: Option<Event>,
}

#[derive(Clone, PartialEq, prost::Oneof)]
pub(crate) enum Event {
    #[prost(message, tag = "1")]
    Press(Press),
    #[prost(message, tag = "2")]
    Swipe(Swipe),
}

pub(crate) const DOWN: i32 = 0;
pub(crate) const UP: i32 = 1;

#[derive(Clone, PartialEq, prost::Message)]
pub(crate) struct Press {
    #[prost(message, optional, tag = "1")]
    pub action: Option<PressAction>,
    #[prost(int32, tag = "2")]
    pub direction: i32,
}

#[derive(Clone, PartialEq, prost::Message)]
pub(crate) struct PressAction {
    #[prost(oneof = "Action", tags = "1, 2, 3")]
    pub action: Option<Action>,
}

#[derive(Clone, PartialEq, prost::Oneof)]
pub(crate) enum Action {
    #[prost(message, tag = "1")]
    Touch(Touch),
    #[prost(message, tag = "2")]
    Button(HidButton),
    #[prost(message, tag = "3")]
    Key(Key),
}

#[derive(Clone, PartialEq, prost::Message)]
pub(crate) struct Touch {
    #[prost(message, optional, tag = "1")]
    pub point: Option<Point>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub(crate) struct HidButton {
    #[prost(int32, tag = "1")]
    pub button: i32,
}

#[derive(Clone, PartialEq, prost::Message)]
pub(crate) struct Key {
    #[prost(uint64, tag = "1")]
    pub keycode: u64,
}

#[derive(Clone, PartialEq, prost::Message)]
pub(crate) struct Swipe {
    #[prost(message, optional, tag = "1")]
    pub start: Option<Point>,
    #[prost(message, optional, tag = "2")]
    pub end: Option<Point>,
    #[prost(double, tag = "5")]
    pub delta: f64,
    #[prost(double, tag = "6")]
    pub duration: f64,
}

#[derive(Clone, PartialEq, prost::Message)]
pub(crate) struct HidResponse {}

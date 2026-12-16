//! Runtime resource management. Phase 1 so far: the frame lease pool, the history
//! ring and the session that ties them to a capture source. Not yet implemented:
//! latency diagnostics, concurrent history access. See `docs/phase1-design.md`.
#![forbid(unsafe_code)]

mod applications;
mod history;
mod input;
mod interaction;
mod lease;
mod session;
mod target_scope;
mod track;

pub use applications::{Applications, LaunchId, WindowRelation};
pub use history::{
    Activity, ChangedFrames, Changes, Coverage, FrameSummary, History, HistoryConfig, Motion,
    MotionRegionActivity, MotionUnchangedSample, PRIOR_ACTIVITY_MIN_FRAMES, Response,
    ScopedResponse, motion_timing,
};
pub use input::{
    CURSOR_SLACK, DeliveryError, InputActionRequest, InputControl, InputSink, LeaseInfo,
    MAX_LEASE_NS, MAX_TYPE_UNITS, ScreenAction, Target,
};
pub use interaction::{InteractionFrame, InteractionResult, Interactions};
pub use lease::{Lease, LeasePool, Offer, PoolStats};
pub use session::{
    CancelToken, CaptureState, Diagnostics, Freshness, LATENCY_WINDOW, LatencySummary, Pump,
    Session, SessionConfig, SessionStats,
};
pub use target_scope::TargetScope;
pub use track::{
    COMPONENT_MIN_IOU, ComponentScope, ComponentTracks, FrameTracks, Link, LostReason, LostTrack,
    MOST_COMPONENT_SCOPES, MOST_KEY_BYTES, MOST_OBSERVATIONS, Observed, TRACK_METHOD,
    TrackedObservation, Tracker, iou,
};

//! OS-neutral Skydive-style Windows UI engine (theme, companion physics, draw overlay,
//! layout, onboarding, and app state).

pub mod app_state;
pub mod buddy;
pub mod draw;
pub mod flight;
pub mod layout;
pub mod onboarding;
pub mod theme;

pub use app_state::{AppSettings, ClockBreakdown, DayGroup, StepRecord, StepStatus, TaskBook, TaskRecord, UiBridge};
pub use buddy::{BuddyFrame, BuddyModel, BuddyState, ConfirmKeyAction, ConfirmRejectReason, ConfirmState};
pub use draw::{DrawBoard, DrawError, DrawEventPayload, DrawHit, DrawItem};
pub use flight::{Flight, FlightSample, FlightSpeed};
pub use layout::Rect;
pub use onboarding::{OnboardingFacts, OnboardingFlow, OnboardingStep, OnboardingTab, PermissionFocus, ProviderId};
pub use theme::{Color, Palette, Point2D, Spring1D, Spring2D, SpringPreset, ThemeConfig, ThemeMode, Typography};

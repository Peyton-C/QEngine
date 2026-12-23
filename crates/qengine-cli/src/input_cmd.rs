//! input: the CLI over qengine_core::input and controls.

use crate::{Ctx, Outcome};
use clap::{Args, Subcommand};
use qengine_core::controls::{self, Midi};
use qengine_core::input::{self, Gesture, Observe, Panel, PanelRequest, TouchRequest};
use qengine_core::screen::Region;
use qengine_core::{Error, Result};
use std::time::Duration;

#[derive(Args)]
pub struct InputArgs {
    pub session: String,
    #[command(subcommand)]
    pub command: InputCmd,
}

/// What every kind of input takes.
#[derive(Args)]
pub struct Common {
    /// Watch the screen, or this part of it, and fail unless it changes after
    /// the input.
    #[arg(long, value_name = "screen|X,Y,W,H")]
    pub observe: Option<String>,
    /// The display to touch and to watch, from 0. Needed when the device has
    /// more than one.
    #[arg(long, value_name = "N")]
    pub head: Option<u32>,
    /// Seconds for the change to come.
    #[arg(long, value_name = "SECONDS", requires = "observe", default_value_t = 10)]
    pub observe_timeout: u64,
    /// Seconds for the input itself, waiting for the monitor or the guest
    /// included.
    #[arg(long, value_name = "SECONDS", default_value_t = 30)]
    pub timeout: u64,
}

#[derive(Args)]
pub struct Touch {
    /// Milliseconds a finger stays down, before moving on in a drag.
    #[arg(long, value_name = "MS", default_value_t = 80)]
    pub hold: u64,
    #[command(flatten)]
    pub common: Common,
}

#[derive(Subcommand)]
pub enum InputCmd {
    /// Touch a point of the screen, in pixels from its top left.
    #[command(allow_negative_numbers = true)]
    Tap {
        x: i64,
        y: i64,
        #[command(flatten)]
        touch: Touch,
    },
    /// Touch a point twice.
    #[command(allow_negative_numbers = true)]
    DoubleTap {
        x: i64,
        y: i64,
        /// Milliseconds between the two.
        #[arg(long, value_name = "MS", default_value_t = 80)]
        gap: u64,
        #[command(flatten)]
        touch: Touch,
    },
    /// Move a finger from one point to another.
    #[command(allow_negative_numbers = true)]
    Drag {
        x1: i64,
        y1: i64,
        x2: i64,
        y2: i64,
        /// Milliseconds the way takes.
        #[arg(long, value_name = "MS", default_value_t = 500)]
        duration: u64,
        #[command(flatten)]
        touch: Touch,
    },
    /// List the panel's controls, and where each was seen to act.
    Controls,
    /// Work one of the panel's controls. Needs `access prepare`.
    #[command(allow_negative_numbers = true)]
    Control {
        name: String,
        /// press, turn, touch or set.
        action: String,
        /// A pad's velocity, a turn's steps, or what a knob is set to.
        value: Option<i64>,
        /// Milliseconds a press or touch lasts, 80 by default.
        #[arg(long, value_name = "MS")]
        hold: Option<u64>,
        #[command(flatten)]
        common: Common,
    },
    /// Send a raw MIDI message as the panel would. Needs `access prepare`.
    #[command(subcommand)]
    Midi(MidiCmd),
}

#[derive(Subcommand)]
pub enum MidiCmd {
    /// A note on, and off after --hold.
    #[command(allow_negative_numbers = true)]
    Press {
        /// 0 to 15.
        channel: i64,
        note: i64,
        /// Milliseconds the note lasts, 80 by default.
        #[arg(long, value_name = "MS")]
        hold: Option<u64>,
        /// Send the note that stops MPC listening to ACVA3's panel.
        #[arg(long)]
        allow_panel_stop: bool,
        #[command(flatten)]
        common: Common,
    },
    /// A control change.
    #[command(allow_negative_numbers = true)]
    Cc {
        /// 0 to 15.
        channel: i64,
        cc: i64,
        value: i64,
        #[command(flatten)]
        common: Common,
    },
    /// A SysEx message, F0 to F7 in hex.
    Sysex {
        #[arg(required = true)]
        hex: Vec<String>,
        #[command(flatten)]
        common: Common,
    },
}

impl Common {
    fn observe(&self) -> Result<Option<Observe>> {
        let Some(what) = &self.observe else { return Ok(None) };
        if self.observe_timeout == 0 {
            return Err(Error::invalid(
                "invalid_arguments",
                "--observe-timeout takes at least 1 second",
            ));
        }
        Ok(Some(Observe {
            region: match what.as_str() {
                "screen" => None,
                r => Some(Region::parse(r)?),
            },
            timeout: Duration::from_secs(self.observe_timeout),
        }))
    }
}

fn touch(ctx: &Ctx, id: &str, gesture: Gesture, at: (i64, i64), t: &Touch) -> Result<serde_json::Value> {
    let req = TouchRequest {
        gesture,
        at,
        head: t.common.head,
        hold: Duration::from_millis(t.hold),
        observe: t.common.observe()?,
        timeout: Duration::from_secs(t.common.timeout),
    };
    input::touch(&ctx.repo()?, id, &req, input::catch_signals())
}

fn panel(ctx: &Ctx, id: &str, panel: Panel, c: &Common) -> Result<serde_json::Value> {
    if c.head.is_some() && c.observe.is_none() {
        return Err(Error::invalid(
            "invalid_arguments",
            "--head names the display to --observe here; a control has none of its own",
        ));
    }
    let req = PanelRequest {
        panel,
        head: c.head,
        observe: c.observe()?,
        timeout: Duration::from_secs(c.timeout),
    };
    input::panel(&ctx.repo()?, id, &req, input::catch_signals())
}

pub fn input(ctx: &Ctx, a: InputArgs) -> Outcome {
    let id = a.session.as_str();
    let ms = Duration::from_millis;
    let (operation, result) = match a.command {
        InputCmd::Tap { x, y, touch: t } => ("input.tap", touch(ctx, id, Gesture::Tap, (x, y), &t)),
        InputCmd::DoubleTap { x, y, gap, touch: t } => (
            "input.double_tap",
            touch(ctx, id, Gesture::DoubleTap { gap: ms(gap) }, (x, y), &t),
        ),
        InputCmd::Drag {
            x1,
            y1,
            x2,
            y2,
            duration,
            touch: t,
        } => {
            let g = Gesture::Drag {
                to: (x2, y2),
                duration: ms(duration),
            };
            ("input.drag", touch(ctx, id, g, (x1, y1), &t))
        }
        InputCmd::Controls => ("input.controls", ctx.repo().and_then(|repo| controls::list(&repo, id))),
        InputCmd::Control {
            name,
            action,
            value,
            hold,
            common,
        } => {
            let p = Panel::Control {
                name,
                action,
                value,
                hold,
            };
            ("input.control", panel(ctx, id, p, &common))
        }
        InputCmd::Midi(m) => {
            let (m, common) = match m {
                MidiCmd::Press {
                    channel,
                    note,
                    hold,
                    allow_panel_stop,
                    common,
                } => (
                    Midi::Press {
                        channel,
                        note,
                        hold,
                        allow_panel_stop,
                    },
                    common,
                ),
                MidiCmd::Cc {
                    channel,
                    cc,
                    value,
                    common,
                } => (Midi::Cc { channel, cc, value }, common),
                MidiCmd::Sysex { hex, common } => (Midi::Sysex { hex }, common),
            };
            ("input.midi", panel(ctx, id, Panel::Midi(m), &common))
        }
    };
    Outcome {
        operation,
        id: Some(a.session),
        result,
    }
}

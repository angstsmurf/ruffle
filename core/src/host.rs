//! Host control of the root movie, for embedders that drive a SWF the way
//! Director's Flash Asset Xtra does: frame control on the root timeline and
//! Flash Player's `SetVariable` / `GetVariable` host calls (AVM1 only).

use crate::avm1::{Activation, ActivationIdentifier, Value};
use crate::display_object::TDisplayObject;
use crate::display_object::{GotoInfo, StopOrPlay};
use crate::player::Player;
use crate::string::AvmString;

/// The root clip's current frame (1-based), or 0 without a root clip.
pub fn root_current_frame(player: &mut Player) -> u16 {
    player.mutate_with_update_context(|ctx| {
        ctx.stage
            .root_clip()
            .and_then(|c| c.as_movie_clip())
            .map_or(0, |mc| mc.current_frame())
    })
}

/// The root clip's frame count from the SWF header.
pub fn root_total_frames(player: &mut Player) -> u16 {
    player.mutate_with_update_context(|ctx| ctx.root_swf.num_frames())
}

/// Whether the root clip's timeline is playing.
pub fn root_playing(player: &mut Player) -> bool {
    player.mutate_with_update_context(|ctx| {
        ctx.stage
            .root_clip()
            .and_then(|c| c.as_movie_clip())
            .is_some_and(|mc| mc.playing())
    })
}

/// Start the root timeline.
pub fn root_play(player: &mut Player) {
    if !player.is_playing() {
        player.set_is_playing(true);
    }
    player.mutate_with_update_context(|ctx| {
        if let Some(mc) = ctx.stage.root_clip().and_then(|c| c.as_movie_clip()) {
            mc.play();
        }
    });
}

/// Stop the root timeline.
pub fn root_stop(player: &mut Player) {
    player.mutate_with_update_context(|ctx| {
        if let Some(mc) = ctx.stage.root_clip().and_then(|c| c.as_movie_clip()) {
            mc.stop(ctx);
        }
        Player::run_actions(ctx);
    });
}

/// Go to a frame of the root timeline (1-based) and run its actions.
/// Like the Flash Asset Xtra's `goToFrame`, this keeps the play state.
pub fn root_goto_frame(player: &mut Player, frame: u16) {
    player.mutate_with_update_context(|ctx| {
        if let Some(mc) = ctx.stage.root_clip().and_then(|c| c.as_movie_clip()) {
            let stop_or_play = if mc.playing() {
                StopOrPlay::Play
            } else {
                StopOrPlay::Stop
            };
            mc.goto_frame(ctx, GotoInfo { frame, stop_or_play });
        }
        Player::run_actions(ctx);
    });
}

/// Frame number (1-based) of a root timeline label, or 0.
pub fn root_frame_of_label(player: &mut Player, label: &str) -> u16 {
    player.mutate_with_update_context(|ctx| {
        let label = ruffle_wstr::WString::from_utf8(label);
        ctx.stage
            .root_clip()
            .and_then(|c| c.as_movie_clip())
            .and_then(|mc| mc.frame_label_to_number(&label, ctx))
            .unwrap_or(0)
    })
}

/// Flash Player's `SetVariable(path, value)`: the path resolves from the
/// root clip as in ActionScript; the value is always a string.
pub fn set_variable(player: &mut Player, path: &str, value: &str) -> bool {
    player.mutate_with_update_context(|ctx| {
        let Some(root) = ctx.stage.root_clip() else {
            return false;
        };
        if root.movie().is_action_script_3() {
            return false;
        }
        let ok = {
            let mut activation = Activation::from_nothing(
                ctx,
                ActivationIdentifier::root("[Host SetVariable]"),
                root,
            );
            let path = AvmString::new_utf8(activation.gc(), path);
            let value = AvmString::new_utf8(activation.gc(), value);
            activation.set_variable(path, Value::String(value)).is_ok()
        };
        Player::run_actions(ctx);
        ok
    })
}

/// Flash Player's `GetVariable(path)`, coerced to a string; `None` when the
/// variable is undefined.
pub fn get_variable(player: &mut Player, path: &str) -> Option<String> {
    player.mutate_with_update_context(|ctx| {
        let root = ctx.stage.root_clip()?;
        if root.movie().is_action_script_3() {
            return None;
        }
        let mut activation = Activation::from_nothing(
            ctx,
            ActivationIdentifier::root("[Host GetVariable]"),
            root,
        );
        let path = AvmString::new_utf8(activation.gc(), path);
        let value = activation.get_variable(path).ok()?;
        let value: Value = value.into();
        if matches!(value, Value::Undefined) {
            return None;
        }
        let s = value.coerce_to_string(&mut activation).ok()?;
        Some(s.to_utf8_lossy().into_owned())
    })
}

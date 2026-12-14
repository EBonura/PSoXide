//! Cockpit state follows simulation ticks. Each ordering table owns a
//! separate resident command list until the GPU has consumed that frame.
use super::*;
use crate::cockpit::{HudVram, Panel, State};
use psx_engine::OtFrame;
use psx_game_runtime::vitality::VitalityChannelId;

#[path = "stance_hud_ready.rs"]
mod ready;

static mut HUD: StanceHud = StanceHud {
    panels: [Panel::new(), Panel::new()],
    vram: None,
    state: None,
    last_interrupt: None,
    cue: ready::ReturnCue::new(false),
};
pub(crate) fn hud() -> &'static mut StanceHud {
    // SAFETY: single-threaded scene, accessed sequentially in update and render.
    unsafe { &mut *core::ptr::addr_of_mut!(HUD) }
}

pub(crate) struct StanceHud {
    panels: [Panel; 2],
    vram: Option<HudVram>,
    state: Option<State>,
    pub(crate) last_interrupt: Option<(usize, u32)>,
    cue: ready::ReturnCue,
}

impl StanceHud {
    pub(crate) fn init(&mut self, input: &State) {
        self.last_interrupt = None;
        self.state = None;
        self.cue = ready::ReturnCue::new(input.charge < 56);
        self.vram = if cfg!(feature = "stance-hud-off") {
            None
        } else {
            upload_stance_hud()
        };
        for panel in &mut self.panels {
            panel.invalidate();
        }
        self.update(input);
    }
    pub(crate) fn update(&mut self, input: &State) {
        self.cue.step(input.charge < 56);
        self.state = Some(State {
            flash: self.cue.lit(),
            ..*input
        });
    }
    pub(crate) fn link<const DEPTH: usize>(&mut self, ot: &mut OtFrame<'_, DEPTH>, table: usize) {
        if let (Some(state), Some(vram)) = (self.state, self.vram.as_ref()) {
            let (ptr, tag) = self.panels[table & 1].packet(state, vram);
            // SAFETY: tag followed by its counted payload in static storage.
            // The arena fence retires this table before we use it again.
            unsafe { ot.add_raw_tag_high_unchecked(0, ptr, tag) }
        }
    }
}
impl Playtest {
    pub(crate) fn stance_hud_input(&mut self) -> State {
        let actor = self.game_entities.actor();
        let hp = actor.health;
        let en = actor.flow.energy.min(100);
        let shot = self.game_entities.actor_stats().shot_cost;
        let remaining = u32::from(actor.stance.swap_cooldown());
        let duration = u32::from(self.player_stance_config.swap_cooldown_ticks).max(1);
        State {
            hp: (u32::from(hp.current()) * 100)
                .div_ceil(u32::from(hp.maximum()).max(1))
                .min(100) as u16,
            en,
            shots: en.checked_div(shot).unwrap_or(0).min(99),
            zenith: actor.stance.active() == VitalityChannelId::Two,
            charge: 56 - (remaining.min(duration) * 56).div_ceil(duration) as u16,
            flash: false,
            status: if self.hook_attached.is_some() {
                3
            } else if self.lock_target.is_some() {
                2
            } else if self.ranged_ready.aiming() {
                1
            } else {
                0
            },
        }
    }
}

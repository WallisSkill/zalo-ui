//! WiS Zalo startup intro: a short branded overlay painted over the first frames.
//!
//! The app keeps loading underneath (worker, threads, avatars), so the intro never
//! delays startup; it only hides the first, still-empty frames. Any click or key skips it.

use eframe::egui::{self, Align2, Color32, FontId, Id, Order, Pos2, Rect, Sense, Stroke, TextureHandle, Vec2};

/// Full intro length in seconds (logo in → hold → fade out).
const FULL_SECS: f64 = 2.1;
/// Length when the user turned UI animations off: a brief, static splash.
const REDUCED_SECS: f64 = 0.6;

const BG: Color32 = Color32::from_rgb(5, 5, 7);
const TITLE: Color32 = Color32::from_rgb(245, 245, 247);
const SUBTITLE: Color32 = Color32::from_rgb(150, 150, 156);
const ACCENT: Color32 = Color32::from_rgb(245, 245, 247);
const GOLD: Color32 = Color32::from_rgb(245, 197, 24);

#[derive(Default)]
pub(crate) struct IntroState {
    started_at: Option<f64>,
    done: bool,
}

impl IntroState {
    pub(crate) fn is_done(&self) -> bool {
        self.done
    }
}

fn clamp01(x: f32) -> f32 {
    x.clamp(0.0, 1.0)
}

/// Cubic ease-out.
fn ease_out(t: f32) -> f32 {
    1.0 - (1.0 - clamp01(t)).powi(3)
}

/// Ease-out with a small overshoot, for the logo pop-in.
fn ease_out_back(t: f32) -> f32 {
    let t = clamp01(t);
    let c1 = 1.4;
    let c3 = c1 + 1.0;
    1.0 + c3 * (t - 1.0).powi(3) + c1 * (t - 1.0).powi(2)
}

fn with_alpha(c: Color32, a: f32) -> Color32 {
    let a = clamp01(a);
    Color32::from_rgba_unmultiplied(c.r(), c.g(), c.b(), (c.a() as f32 * a) as u8)
}

/// Paint the intro overlay for this frame. Returns `true` while it is still showing.
pub(crate) fn show(
    ctx: &egui::Context,
    state: &mut IntroState,
    logo: Option<&TextureHandle>,
    animations: bool,
) -> bool {
    if state.done {
        return false;
    }
    let now = ctx.input(|i| i.time);
    let start = *state.started_at.get_or_insert(now);
    let total = if animations { FULL_SECS } else { REDUCED_SECS };
    let t = (now - start) as f32;

    let skip = ctx.input(|i| i.pointer.any_pressed() || i.events.iter().any(|e| matches!(e, egui::Event::Key { pressed: true, .. })));
    if t as f64 >= total || skip {
        state.done = true;
        ctx.request_repaint();
        return false;
    }

    // Fade the whole overlay out over the last 0.35s (or 0.15s reduced).
    let fade_len = if animations { 0.35 } else { 0.15 };
    let overlay_alpha = clamp01(((total as f32) - t) / fade_len);

    let screen = ctx.screen_rect();
    egui::Area::new(Id::new("wis_intro_overlay"))
        .order(Order::Tooltip)
        .fixed_pos(screen.min)
        .interactable(true)
        .show(ctx, |ui| {
            // Swallow pointer input so nothing underneath reacts while the intro is up.
            let _ = ui.allocate_rect(screen, Sense::click_and_drag());
            let p = ui.painter();
            p.rect_filled(screen, 0.0, with_alpha(BG, overlay_alpha));

            let center = screen.center() - Vec2::new(0.0, 28.0);
            let (logo_k, text_k, bar_k) = if animations {
                (
                    ease_out_back(t / 0.55),
                    ease_out((t - 0.35) / 0.45),
                    clamp01((t - 0.2) / 1.4),
                )
            } else {
                (1.0, 1.0, clamp01(t / REDUCED_SECS as f32))
            };

            // Thin gold underline below the logo (WiS accent), grows with the logo.
            let line_w = 56.0 * clamp01(logo_k);
            p.line_segment(
                [
                    Pos2::new(center.x - line_w / 2.0, center.y + 78.0),
                    Pos2::new(center.x + line_w / 2.0, center.y + 78.0),
                ],
                Stroke::new(2.0_f32, with_alpha(GOLD, overlay_alpha * clamp01(logo_k))),
            );

            // Logo card.
            let side = 132.0 * logo_k.max(0.0);
            if side > 1.0 {
                let rect = Rect::from_center_size(center, Vec2::splat(side));
                let tint = with_alpha(Color32::WHITE, overlay_alpha * clamp01(logo_k * 1.5));
                if let Some(tex) = logo {
                    p.image(
                        tex.id(),
                        rect,
                        Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                        tint,
                    );
                } else {
                    p.rect_filled(rect, side * 0.11, with_alpha(Color32::from_rgb(30, 30, 33), overlay_alpha));
                    p.text(center, Align2::CENTER_CENTER, "WiS", FontId::proportional(side * 0.32), tint);
                }
            }

            // Title + tagline slide up into place.
            let rise = (1.0 - text_k) * 14.0;
            let title_pos = Pos2::new(screen.center().x, center.y + 104.0 + rise);
            p.text(
                title_pos,
                Align2::CENTER_CENTER,
                "WiS Zalo",
                FontId::proportional(30.0),
                with_alpha(TITLE, text_k * overlay_alpha),
            );
            p.text(
                title_pos + Vec2::new(0.0, 32.0),
                Align2::CENTER_CENTER,
                "Nhẹ · Nhanh · Riêng tư",
                FontId::proportional(14.0),
                with_alpha(SUBTITLE, text_k * overlay_alpha),
            );

            // Thin loading bar.
            let bar_w = 180.0;
            let bar_y = title_pos.y + 70.0;
            let track = Rect::from_center_size(Pos2::new(screen.center().x, bar_y), Vec2::new(bar_w, 3.0));
            p.rect_filled(track, 1.5, with_alpha(Color32::from_rgb(48, 48, 52), overlay_alpha * text_k));
            let fill = Rect::from_min_size(track.min, Vec2::new(bar_w * ease_out(bar_k), 3.0));
            p.rect_filled(fill, 1.5, with_alpha(ACCENT, overlay_alpha * text_k));
            p.line_segment(
                [fill.right_top(), fill.right_bottom()],
                Stroke::new(1.0_f32, with_alpha(Color32::WHITE, 0.6 * overlay_alpha * text_k)),
            );

            p.text(
                Pos2::new(screen.center().x, screen.max.y - 24.0),
                Align2::CENTER_CENTER,
                concat!("v", env!("CARGO_PKG_VERSION")),
                FontId::proportional(11.0),
                with_alpha(SUBTITLE, 0.7 * overlay_alpha * text_k),
            );
        });

    ctx.request_repaint();
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn easing_hits_endpoints() {
        assert!((ease_out(0.0)).abs() < 1e-6);
        assert!((ease_out(1.0) - 1.0).abs() < 1e-6);
        assert!((ease_out_back(1.0) - 1.0).abs() < 1e-6);
        assert!(ease_out_back(0.0).abs() < 1e-6);
        // Overshoot stays bounded so the logo never pops far past its size.
        let peak = (0..=100).map(|i| ease_out_back(i as f32 / 100.0)).fold(0.0, f32::max);
        assert!(peak > 1.0 && peak < 1.15);
    }
}

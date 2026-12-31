//! Full body tracking page: the enable switch, per-tracker live debug and a front-view
//! skeleton sketch of the eight SteamVR generic trackers the headset's body skeleton feeds.

use rune::{El, el, row, spacer, text};
use rune_kit::Kit;

use pico_connect_linux::vr::session::{BODY_TRACKER_BD_JOINTS, BODY_TRACKER_COUNT};

use crate::state::Gui;
use crate::ui::{Tone, group, item, mono, page, panel, pill, switch, tag};

/// Bilingual names of the eight body trackers, in [`BODY_TRACKER_BD_JOINTS`] order.
const TRACKER_NAMES: [(&str, &str); BODY_TRACKER_COUNT] = [
    ("胸部", "Chest"),
    ("腰部", "Waist"),
    ("左肘", "Left elbow"),
    ("右肘", "Right elbow"),
    ("左膝", "Left knee"),
    ("右膝", "Right knee"),
    ("左脚", "Left foot"),
    ("右脚", "Right foot"),
];

/// Skeleton bones as pairs of tracker indices, drawn in the front-view sketch.
const BONES: [(usize, usize); 7] = [
    (0, 1), // chest — waist
    (0, 2), // chest — left elbow
    (0, 3), // chest — right elbow
    (1, 4), // waist — left knee
    (1, 5), // waist — right knee
    (4, 6), // left knee — left foot
    (5, 7), // right knee — right foot
];

pub fn view(s: &Gui, k: &Kit) -> El {
    let c = &s.cfg;
    let vr = &s.vr;
    let f = s.features();

    // ---- Enable -----------------------------------------------------------------------
    let mut rows = Vec::new();
    if f.body_tracking {
        rows.push(item(
            k,
            s.t("全身追踪", "Full body tracking"),
            switch(k, c.enable_body_tracking, |s| {
                s.cfg.enable_body_tracking = !s.cfg.enable_body_tracking;
                s.push_tracking();
            }),
        ));
        rows.push(item(
            k,
            s.t("追踪器数据", "Tracker data"),
            live_pill(k, s, vr.body_tracking_active),
        ));
    } else {
        // The body skeleton event rides the PICO Connect 20.x VR event stream only.
        rows.push(item(
            k,
            s.t("全身追踪", "Full body tracking"),
            pill(
                k,
                s.t("仅 PICO Space Pro", "PICO Space Pro only"),
                Tone::Idle,
            ),
        ));
    }
    let enable = group(
        k,
        s.t("全身追踪", "Full body tracking"),
        Some(tag(k, s.t("实时生效", "Live"))),
        rows,
    );

    // ---- Debug: one row per tracker ----------------------------------------------------
    let debug_rows: Vec<El> = (0..BODY_TRACKER_COUNT)
        .map(|i| {
            let t = &vr.body_trackers[i];
            let (zh, en) = TRACKER_NAMES[i];
            let age = t
                .last_updated
                .map(|lu| lu.elapsed().as_millis())
                .map(|ms| format!("{ms} ms"))
                .unwrap_or_else(|| "—".to_owned());
            item(
                k,
                s.t(zh, en),
                row()
                    .gap(10.0)
                    .center_y()
                    .child(live_pill(k, s, t.active))
                    .child(mono(k, age))
                    .child(mono(
                        k,
                        format!("{:+.2}  {:+.2}  {:+.2}", t.pos[0], t.pos[1], t.pos[2]),
                    )),
            )
        })
        .collect();
    let debug = group(
        k,
        s.t("调试", "Debug"),
        Some(tag(k, s.t("过期 500 ms", "stale after 500 ms"))),
        debug_rows,
    );

    // ---- Front-view skeleton sketch ----------------------------------------------------
    let (cw, ch, pad) = (280.0, 230.0, 20.0);
    let active_pts: Vec<(usize, f32, f32)> = (0..BODY_TRACKER_COUNT)
        .filter(|&i| vr.body_trackers[i].active)
        .map(|i| (i, vr.body_trackers[i].pos[0], vr.body_trackers[i].pos[1]))
        .collect();
    let sketch = if active_pts.is_empty() {
        el().size(cw, ch)
            .radius(10.0)
            .fill(k.c.layer_02)
            .center()
            .child(mono(k, s.t("等待身体数据", "Waiting for body data")))
    } else {
        // Auto-fit the active trackers into the canvas: x to the right, y up (front view).
        let min_x = active_pts.iter().map(|p| p.1).fold(f32::INFINITY, f32::min);
        let max_x = active_pts
            .iter()
            .map(|p| p.1)
            .fold(f32::NEG_INFINITY, f32::max);
        let min_y = active_pts.iter().map(|p| p.2).fold(f32::INFINITY, f32::min);
        let max_y = active_pts
            .iter()
            .map(|p| p.2)
            .fold(f32::NEG_INFINITY, f32::max);
        let range_x = (max_x - min_x).max(0.3);
        let range_y = (max_y - min_y).max(0.3);
        let scale = ((cw - 2.0 * pad) / range_x).min((ch - 2.0 * pad) / range_y);
        let off_x = (cw - (max_x - min_x) * scale) / 2.0;
        let off_y = (ch - (max_y - min_y) * scale) / 2.0;
        let mut proj: [Option<(f32, f32)>; BODY_TRACKER_COUNT] = std::array::from_fn(|_| None);
        for &(i, x, y) in &active_pts {
            proj[i] = Some((
                off_x + (x - min_x) * scale,
                off_y + (max_y - y) * scale, // screen y grows downwards
            ));
        }
        let mut canvas = el().size(cw, ch).radius(10.0).fill(k.c.layer_02);
        for &(a, b) in &BONES {
            if let (Some((ax, ay)), Some((bx, by))) = (proj[a], proj[b]) {
                let dx = bx - ax;
                let dy = by - ay;
                let len = dx.hypot(dy).max(1.0);
                // A thin bar whose centre sits on the bone midpoint, turned to the bone angle.
                canvas = canvas.child(
                    el().absolute((ax + bx) / 2.0 - len / 2.0, (ay + by) / 2.0 - 1.0)
                        .size(len, 2.0)
                        .radius(1.0)
                        .fill(k.c.border_base)
                        .rotate(dy.atan2(dx)),
                );
            }
        }
        for &(i, _, _) in &active_pts {
            if let Some((px, py)) = proj[i] {
                canvas = canvas.child(
                    el().absolute(px - 5.0, py - 5.0)
                        .size(10.0, 10.0)
                        .radius(5.0)
                        .fill(k.c.bg_accent)
                        .key(format!("skel-dot-{i}")),
                );
            }
        }
        canvas
    };
    let skeleton = panel(k)
        .w_full()
        .clip_rounded(12.0)
        .gap(9.0)
        .child(card_head(
            k,
            s.t("骨骼（正面）", "Skeleton (front view)"),
            live_pill(k, s, vr.body_tracking_active),
        ))
        .child(row().w_full().justify_center().pt(6.0).child(sketch))
        .child(mono(
            k,
            format!(
                "BD joints: {} · {} · {}",
                BODY_TRACKER_BD_JOINTS
                    .iter()
                    .map(|j| j.to_string())
                    .collect::<Vec<_>>()
                    .join(","),
                s.t("正面视图", "front view"),
                s.t("8 个 SteamVR 追踪器", "8 SteamVR trackers"),
            ),
        ));

    page(
        k,
        s.t("全身追踪", "Full Body Tracking"),
        None,
        vec![enable, debug, skeleton],
    )
}

fn live_pill(k: &Kit, s: &Gui, active: bool) -> El {
    pill(
        k,
        if active {
            s.t("活跃", "Active")
        } else {
            s.t("等待数据", "Waiting")
        },
        if active { Tone::Good } else { Tone::Idle },
    )
}

fn card_head(k: &Kit, title: &str, trailing: El) -> El {
    row()
        .w_full()
        .center_y()
        .pb(4.0)
        .child(
            text(title.to_owned())
                .font(k.ty.body_medium)
                .color(k.c.text_strong),
        )
        .child(spacer())
        .child(trailing)
}

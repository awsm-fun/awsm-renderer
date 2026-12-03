//! `?mode=motion-aa&refcache=<name>[&scenes=a,b][&mwin=24]` — anti-aliasing
//! quality ON MOVING CONTENT, as the eye sees it (round 5, 2026-12-03).
//!
//! The other gates judge motion by the mean error against a 64-phase
//! reference of each frozen frame. That charges the slight blur of
//! resampled history over whole textured surfaces and barely charges a
//! stair-stepped, crawling silhouette, so tuning by it converged on throwing
//! history away on anything moving (one jittered sample per pixel: no AA
//! where the eye is looking). This mode measures what that trade hides.
//!
//! Lockstep sessions: TAA (the tuning under test), MSAA 4x, no AA, and the
//! reference. Over a window of `mwin` consecutive frames in each moving
//! phase, for X in {TAA, MSAA, no AA}:
//! - **edge_err**: mean per-pixel error vs the reference over E, the edge
//!   band (within 2 px of the moving content, where the reference's luma
//!   gradient is > 24): silhouettes and contrast edges inside the object.
//! - **grad_err**: mean |∇L(X) − ∇L(R)| over E: stair-steps are gradients
//!   of the wrong direction and size.
//! - **crawl**: mean |(L(X_k) − W(X_k−1)) − (L(R_k) − W(R_k−1))| over E
//!   where the warp is valid: frame-to-frame change that motion does not
//!   explain (W warps by frame k's vectors, max-dilated 3x3, Catmull-Rom).
//! - **sharp**: Σ|∇L(X)| / Σ|∇L(R)| over T, the textured inside of the
//!   moving content away from E: the blur guard.
//!
//! Each of edge_err / grad_err / crawl as q = (noAA − X) / (noAA − MSAA):
//! 0 = no AA, 1 = MSAA 4x. PASS at native: every q ≥ 0.75, the worst
//! frame's crawl q ≥ 0.4, and TAA's sharp ≥ 0.85 × MSAA's. Below scale 1
//! (`?scale=`): q ≥ 0.5 and sharp ≥ 0.75 × MSAA's.

use anyhow::{anyhow, Result};
use glam::Vec2;

use crate::gates::{moving_coverage, opts};
use crate::metrics::{
    pixel_error, velocity_consistency_mask, warp_by_velocity_with, within_distance_of_mask, Image,
    Mask, VelocityField, WarpFilter,
};
use crate::modes::reference_cached;
use crate::report::{set_hud, Report};
use crate::session::{gpu_idle, Aa, Session};
use crate::Params;

const EDGE_GRAD: f32 = 24.0;
const TEXTURE_GRAD: f32 = 8.0;

fn luma(img: &Image) -> Vec<f32> {
    img.rgba
        .chunks_exact(4)
        .map(|p| 0.2126 * p[0] as f32 + 0.7152 * p[1] as f32 + 0.0722 * p[2] as f32)
        .collect()
}

/// Central-difference gradient (clamped at the borders).
fn gradient(l: &[f32], w: u32, h: u32) -> Vec<Vec2> {
    let at = |x: i64, y: i64| {
        let x = x.clamp(0, w as i64 - 1) as u32;
        let y = y.clamp(0, h as i64 - 1) as u32;
        l[(y * w + x) as usize]
    };
    let mut g = Vec::with_capacity(l.len());
    for y in 0..h as i64 {
        for x in 0..w as i64 {
            g.push(Vec2::new(
                0.5 * (at(x + 1, y) - at(x - 1, y)),
                0.5 * (at(x, y + 1) - at(x, y - 1)),
            ));
        }
    }
    g
}

async fn read_velocity(s: &Session) -> Result<VelocityField> {
    let (w, h, v) = s
        .renderer
        .debug_read_velocity()
        .await
        .map_err(|e| anyhow!("debug_read_velocity: {e}"))?;
    let mut raw: Vec<Vec2> = v
        .chunks_exact(2)
        .map(|c| {
            let vv = Vec2::new(c[0], c[1]);
            // (2, 2) marks the sky / no surface.
            if (vv.x - 2.0).abs() < 1e-3 && (vv.y - 2.0).abs() < 1e-3 {
                Vec2::ZERO
            } else {
                vv
            }
        })
        .collect();
    // Upscaling: the readback is at render size; nearest to output size.
    let (ow, oh) = s.opts.size;
    if (w, h) != (ow, oh) {
        let mut o = Vec::with_capacity((ow * oh) as usize);
        for y in 0..oh {
            for x in 0..ow {
                let sx = ((x as u64 * w as u64) / ow as u64).min(w as u64 - 1) as u32;
                let sy = ((y as u64 * h as u64) / oh as u64).min(h as u64 - 1) as u32;
                o.push(raw[(sy * w + sx) as usize]);
            }
        }
        raw = o;
    }
    Ok(VelocityField {
        width: ow,
        height: oh,
        v: raw,
    })
}

/// Each pixel takes the longest vector of its 3x3 (the moving object's, at
/// its silhouette), so the outer silhouette pixels ride with it.
fn dilate_max(v: &VelocityField) -> VelocityField {
    let (w, h) = (v.width, v.height);
    let mut out = v.clone();
    for y in 0..h {
        for x in 0..w {
            let mut best = v.get(x, y);
            for dy in -1i64..=1 {
                for dx in -1i64..=1 {
                    let xx = (x as i64 + dx).clamp(0, w as i64 - 1) as u32;
                    let yy = (y as i64 + dy).clamp(0, h as i64 - 1) as u32;
                    let c = v.get(xx, yy);
                    if c.length_squared() > best.length_squared() {
                        best = c;
                    }
                }
            }
            out.v[(y * w + x) as usize] = best;
        }
    }
    out
}

#[derive(Default, Clone)]
struct Acc {
    /// Error over the moving content's own outline (1.5 px either side).
    sil: (f64, u64),
    /// Crawl over the outline.
    sil_crawl: (f64, u64),
    edge: (f64, u64),
    grad: (f64, u64),
    crawl: (f64, u64),
    sharp: (f64, f64),
    /// Per frame crawl means (frame index aligned across X).
    crawl_frames: Vec<f64>,
}

impl Acc {
    fn mean(v: (f64, u64)) -> f64 {
        if v.1 == 0 {
            f64::NAN
        } else {
            v.0 / v.1 as f64
        }
    }
    fn edge(&self) -> f64 {
        Self::mean(self.edge)
    }
    fn sil(&self) -> f64 {
        Self::mean(self.sil)
    }
    fn sil_crawl(&self) -> f64 {
        Self::mean(self.sil_crawl)
    }
    fn grad(&self) -> f64 {
        Self::mean(self.grad)
    }
    fn crawl(&self) -> f64 {
        Self::mean(self.crawl)
    }
    fn sharp(&self) -> f64 {
        if self.sharp.1 <= 0.0 {
            f64::NAN
        } else {
            self.sharp.0 / self.sharp.1
        }
    }
}

fn q(none: f64, msaa: f64, x: f64) -> f64 {
    let d = none - msaa;
    if !d.is_finite() || d.abs() < 1e-3 {
        f64::NAN
    } else {
        (none - x) / d
    }
}

/// One evaluated frame for one X.
struct Frame {
    img: Image,
    l: Vec<f32>,
    g: Vec<Vec2>,
}

impl Frame {
    fn new(img: Image) -> Frame {
        let l = luma(&img);
        let g = gradient(&l, img.width, img.height);
        Frame { img, l, g }
    }
}

#[allow(clippy::too_many_arguments)]
fn measure(
    acc: &mut Acc,
    x: &Frame,
    x_prev: Option<&Frame>,
    r: &Frame,
    r_prev: Option<&Frame>,
    vel: &VelocityField,
    valid: Option<&Mask>,
    e: &Mask,
    t: &Mask,
    sil: &Mask,
) {
    let n = e.bits.len();
    let (w, h) = (x.img.width, x.img.height);
    for i in 0..n {
        if sil.bits[i] {
            let (xx, yy) = (i as u32 % w, i as u32 / w);
            acc.sil.0 += pixel_error(x.img.get(xx, yy), r.img.get(xx, yy)) as f64;
            acc.sil.1 += 1;
        }
        if e.bits[i] {
            let (xx, yy) = (i as u32 % w, i as u32 / w);
            acc.edge.0 += pixel_error(x.img.get(xx, yy), r.img.get(xx, yy)) as f64;
            acc.edge.1 += 1;
            acc.grad.0 += (x.g[i] - r.g[i]).length() as f64;
            acc.grad.1 += 1;
        }
        if t.bits[i] {
            acc.sharp.0 += x.g[i].length() as f64;
            acc.sharp.1 += r.g[i].length() as f64;
        }
    }
    let (Some(xp), Some(rp), Some(valid)) = (x_prev, r_prev, valid) else {
        return;
    };
    let wx = warp_by_velocity_with(&xp.img, vel, Some(valid), WarpFilter::CatmullRom);
    let wr = warp_by_velocity_with(&rp.img, vel, Some(valid), WarpFilter::CatmullRom);
    let lwx = luma(&wx.image);
    let lwr = luma(&wr.image);
    let (mut s, mut c) = (0.0f64, 0u64);
    for i in 0..n {
        if (e.bits[i] || sil.bits[i]) && wx.valid.bits[i] {
            let d = ((x.l[i] - lwx[i]) - (r.l[i] - lwr[i])).abs() as f64;
            if e.bits[i] {
                s += d;
                c += 1;
            }
            if sil.bits[i] {
                acc.sil_crawl.0 += d;
                acc.sil_crawl.1 += 1;
            }
        }
    }
    let _ = h;
    acc.crawl.0 += s;
    acc.crawl.1 += c;
    acc.crawl_frames
        .push(if c == 0 { f64::NAN } else { s / c as f64 });
}

/// The phases a scene is judged in: (label, first frame of the window).
fn windows(s: &Session, win: u32) -> Vec<(String, u32)> {
    let sc = &s.scenario;
    let named: &[&str] = match crate::session::base_scene_name(&sc.scene) {
        "taa-motion" => &["moving", "fast", "spin"],
        "taa-orbit" => &["orbit", "strafe"],
        _ => &[],
    };
    let mut out = Vec::new();
    for n in named {
        if let Some((a, b)) = sc.phase_range(n) {
            // Past the ramp-in; the whole window inside the phase.
            let start = (a + 12).min(b.saturating_sub(win + 1));
            out.push((n.to_string(), start));
        }
    }
    if out.is_empty() {
        let start = 20.min(sc.frames.saturating_sub(win + 1));
        out.push(("all".to_string(), start));
    }
    out
}

async fn run_scene(p: &Params, r: &mut Report, scene: &str, win: u32) -> Result<()> {
    let mut t = Session::open(opts(p, scene, Aa::Taa)).await?;
    let mut m = Session::open(opts(p, scene, Aa::Msaa)).await?;
    let mut n = Session::open(opts(p, scene, Aa::None)).await?;
    for s in [&t, &m, &n] {
        s.assert_lockstep_safe()?;
    }
    let wins = windows(&t, win);
    let total = t.scenario.frames;
    let (w, h) = p.size;
    let native = p.scale >= 0.999;
    for (label, start) in wins {
        let name = format!("motion-aa:{scene}:{label}");
        // Play all three to the frame before the window.
        while t.next_k < start {
            let k = t.next_k;
            t.render_next()?;
            m.render_next()?;
            n.render_next()?;
            gpu_idle(&t.renderer).await;
            gpu_idle(&m.renderer).await;
            gpu_idle(&n.renderer).await;
            set_hud(&format!("taa-tests: motion-aa {scene} k{k}"));
        }
        let mut accs = [Acc::default(), Acc::default(), Acc::default()]; // taa, msaa, none
        let mut prev: Option<([Frame; 3], Frame, VelocityField)> = None;
        let mut e_px = 0u64;
        let end = (start + win).min(total);
        while t.next_k < end {
            let k = t.next_k;
            let (_, ti) = t.render_next_captured().await?;
            let (_, mi) = m.render_next_captured().await?;
            let (_, ni) = n.render_next_captured().await?;
            let ri = reference_cached(&mut n, p).await?;
            let vel = read_velocity(&t).await?;
            let moving = moving_coverage(&t).await?;
            let rf = Frame::new(ri);
            let mut e = Mask::new(w, h, false);
            let mut tx = Mask::new(w, h, false);
            let near = within_distance_of_mask(&moving, 2.0);
            // The outline: within 1.5 px of the moving content on both sides.
            let sil = within_distance_of_mask(&moving, 1.5)
                .and(&within_distance_of_mask(&moving.not(), 1.5));
            for i in 0..e.bits.len() {
                let g = rf.g[i].length();
                e.bits[i] = near.bits[i] && g > EDGE_GRAD;
                tx.bits[i] = moving.bits[i] && !e.bits[i] && g > TEXTURE_GRAD;
            }
            e_px += e.count() as u64;
            // `&mdump=<tag>`: the window's middle frame of each, for eyes.
            if let Some(tag) = crate::url_value("mdump") {
                if k == start + win / 2 {
                    let base = format!("motionaa/{tag}/{}-{label}-k{k}", scene.replace('@', "_"));
                    crate::store::put(&p.store, &format!("{base}-taa.png"), &ti).await?;
                    crate::store::put(&p.store, &format!("{base}-msaa.png"), &mi).await?;
                    crate::store::put(&p.store, &format!("{base}-none.png"), &ni).await?;
                    crate::store::put(&p.store, &format!("{base}-ref.png"), &rf.img).await?;
                }
            }
            let frames = [Frame::new(ti), Frame::new(mi), Frame::new(ni)];
            let (dil, valid) = match &prev {
                Some((_, _, pv)) => (
                    Some(dilate_max(&vel)),
                    Some(velocity_consistency_mask(pv, &vel, 0.5)),
                ),
                None => (None, None),
            };
            for (xi, acc) in accs.iter_mut().enumerate() {
                let (xp, rp) = match &prev {
                    Some((pf, pr, _)) => (Some(&pf[xi]), Some(pr)),
                    None => (None, None),
                };
                measure(
                    acc,
                    &frames[xi],
                    xp,
                    &rf,
                    rp,
                    dil.as_ref().unwrap_or(&vel),
                    valid.as_ref(),
                    &e,
                    &tx,
                    &sil,
                );
            }
            prev = Some((frames, rf, vel));
            set_hud(&format!("taa-tests: motion-aa {scene} {label} k{k}"));
        }
        let [ta, ms, no] = &accs;
        let qe = q(no.edge(), ms.edge(), ta.edge());
        let qg = q(no.grad(), ms.grad(), ta.grad());
        let qc = q(no.crawl(), ms.crawl(), ta.crawl());
        let qs = q(no.sil(), ms.sil(), ta.sil());
        let qsc = q(no.sil_crawl(), ms.sil_crawl(), ta.sil_crawl());
        let worst_qc = ta
            .crawl_frames
            .iter()
            .zip(&ms.crawl_frames)
            .zip(&no.crawl_frames)
            .map(|((t, m), n)| q(*n, *m, *t))
            .filter(|v| v.is_finite())
            .fold(f64::INFINITY, f64::min);
        let sharp_ratio = ta.sharp() / ms.sharp();
        let (q_min, worst_min, sharp_min) = if native {
            (0.75, 0.4, 0.85)
        } else {
            (0.5, f64::NEG_INFINITY, 0.75)
        };
        let ok = qe >= q_min
            && qs >= q_min
            && qsc >= q_min
            && qg >= q_min
            && qc >= q_min
            && worst_qc >= worst_min
            && sharp_ratio >= sharp_min;
        r.emit(
            &name,
            ok,
            &format!(
                "OUTLINE q {qs:.2} crawl q {qsc:.2} (taa/msaa/none err {:.2}/{:.2}/{:.2} crawl {:.2}/{:.2}/{:.2}) \
                 | q edge {qe:.2} grad {qg:.2} crawl {qc:.2} (worst frame {worst_qc:.2}); sharp TAA/MSAA {sharp_ratio:.2} \
                 | taa/msaa/none: edge {:.2}/{:.2}/{:.2} grad {:.2}/{:.2}/{:.2} crawl {:.2}/{:.2}/{:.2} sharp {:.2}/{:.2}/{:.2} \
                 | edge band {} px/frame, k{start}..{end} ({})",
                ta.sil(),
                ms.sil(),
                no.sil(),
                ta.sil_crawl(),
                ms.sil_crawl(),
                no.sil_crawl(),
                ta.edge(),
                ms.edge(),
                no.edge(),
                ta.grad(),
                ms.grad(),
                no.grad(),
                ta.crawl(),
                ms.crawl(),
                no.crawl(),
                ta.sharp(),
                ms.sharp(),
                no.sharp(),
                e_px / win.max(1) as u64,
                crate::hooks::tune_label(),
            ),
        );
    }
    t.destroy();
    m.destroy();
    n.destroy();
    Ok(())
}

pub async fn motion_aa_mode(p: &Params, r: &mut Report) {
    if p.refcache.is_none() {
        r.emit(
            "motion-aa",
            false,
            "needs ?refcache= (the references are slow to build)",
        );
        return;
    }
    let win = crate::url_value("mwin")
        .and_then(|v| v.parse().ok())
        .unwrap_or(24u32);
    let scenes: Vec<String> = if p.scenes_given {
        p.scenes.clone()
    } else {
        vec![
            "taa-motion".into(),
            "taa-motion@spin".into(),
            "taa-orbit".into(),
        ]
    };
    for scene in scenes {
        if let Err(e) = run_scene(p, r, &scene, win).await {
            r.emit(
                &format!("motion-aa:{scene}"),
                false,
                &format!("error: {e:#}"),
            );
        }
    }
}

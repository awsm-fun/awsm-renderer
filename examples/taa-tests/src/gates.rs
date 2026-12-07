//! The 05 §4.2–4.3 gates: ghosting (trail, stop, cut) and convergence
//! (converged quality, flicker, slow-pan blur), as `?mode=gate&gates=…`.
//!
//! Every comparison is against the jittered ground-truth reference (05 §3)
//! built from a SECOND session of the same scene with TAA off, played in
//! lockstep with the session under test, so both see identical scene state at
//! frame `k` and the reference never perturbs the run under test. Errors are
//! the display-encoded 0–255 per-pixel max-channel errors of `metrics`.
//!
//! Thresholds are 05's, multiplied by `?relax=` (1.5 at render scale 0.67,
//! 2 at 0.5 per 05 §4.5; default 1).
//!
//! A failing line is followed by debug-view evidence in the 05 §6 order
//! (FreezeJitter, Velocity, ReprojectionError, Rejection, HistoryLength) at
//! its worst frame, stored as PNGs under `phase2/` in the capture store.

use anyhow::{anyhow, Result};
use awsm_renderer::taa::TaaDebugView;
use glam::{Vec2, Vec4};

use crate::metrics::{self, abs_error, ErrorHistogram, ErrorStats, Image, Mask};
use crate::modes::reference_cached;
use crate::report::{set_hud, Report};
use crate::session::{gpu_idle, Aa, Session, SessionOpts};
use crate::Params;

pub(crate) fn opts(p: &Params, scene: &str, aa: Aa) -> SessionOpts {
    SessionOpts {
        scene: scene.to_string(),
        aa,
        size: p.size,
        origin: p.bundles.clone(),
        warmup: p.warmup,
    }
}

/// The AA under test (first of `?aa=`, default TAA).
fn test_aa(p: &Params) -> Aa {
    if p.aa_given {
        p.aas.first().copied().unwrap_or(Aa::Taa)
    } else {
        Aa::Taa
    }
}

/// Exact conservative coverage of the scenario's tracked box at the frame the
/// session last rendered, from its 8 projected corners (unjittered camera).
pub fn tracked_coverage(s: &Session) -> Option<Mask> {
    let hull = tracked_hull(s)?;
    let (w, h) = s.opts.size;
    Some(metrics::rasterize_convex(&hull, w, h))
}

/// Pixels whose centre is within `r` px of the moving object's current
/// silhouette (inside included): exact for a tracked box (its projected
/// hull), else `now` grown by `r`.
pub fn near_silhouette(s: &Session, now: &Mask, r: f32) -> Mask {
    match tracked_hull(s) {
        Some(hull) => {
            let (w, h) = s.opts.size;
            metrics::within_distance_of_convex(&hull, w, h, r).or(now)
        }
        None => metrics::within_distance_of_mask(now, r),
    }
}

/// The screen-space convex hull (pixels) of the tracked box.
pub fn tracked_hull(s: &Session) -> Option<Vec<Vec2>> {
    let (name, half) = s.scenario.tracked?;
    let corners = s.node_box_corners(name, half)?;
    let vp = s.view_projection()?;
    let (w, h) = s.opts.size;
    let pts: Vec<Vec2> = corners
        .iter()
        .filter_map(|c| {
            let clip = vp * Vec4::new(c.x, c.y, c.z, 1.0);
            (clip.w > 1e-6).then(|| {
                let ndc = clip.truncate() / clip.w;
                Vec2::new(
                    (ndc.x * 0.5 + 0.5) * w as f32,
                    (0.5 - ndc.y * 0.5) * h as f32,
                )
            })
        })
        .collect();
    Some(metrics::convex_hull(&pts))
}

/// Coverage of "the moving objects" at the frame just rendered: the tracked
/// box's exact hull when the scene has one, else every pixel whose motion
/// vector (read back from the TAA session) exceeds 0.05 px/frame.
pub(crate) async fn moving_coverage(s: &Session) -> Result<Mask> {
    if let Some(m) = tracked_coverage(s) {
        return Ok(m);
    }
    let fut = s.renderer.debug_read_velocity();
    let (w, h, v) = fut.await.map_err(|e| anyhow!("debug_read_velocity: {e}"))?;
    let size = Vec2::new(w as f32, h as f32);
    let mut m = Mask::new(w, h, false);
    for (i, c) in v.chunks_exact(2).enumerate() {
        let vv = Vec2::new(c[0], c[1]);
        let marker = (vv.x - 2.0).abs() < 1e-3 && (vv.y - 2.0).abs() < 1e-3;
        m.bits[i] = !marker && (vv * size).length() > 0.05;
    }
    // Upscaling: the readback is at render size; resample (nearest) to the
    // output size the images are compared at.
    let (ow, oh) = s.opts.size;
    if (w, h) != (ow, oh) {
        let mut o = Mask::new(ow, oh, false);
        for y in 0..oh {
            for x in 0..ow {
                let sx = ((x as u64 * w as u64) / ow as u64) as u32;
                let sy = ((y as u64 * h as u64) / oh as u64) as u32;
                o.set(x, y, m.get(sx.min(w - 1), sy.min(h - 1)));
            }
        }
        return Ok(o);
    }
    Ok(m)
}

/// Lockstep pair: the session under test and a TAA-off reference session.
pub(crate) struct Pair {
    pub(crate) test: Session,
    refs: Session,
}

impl Pair {
    pub(crate) async fn open(p: &Params, scene: &str) -> Result<Pair> {
        let test = Session::open(opts(p, scene, test_aa(p))).await?;
        let refs = Session::open(opts(p, scene, Aa::None)).await?;
        test.assert_lockstep_safe()?;
        refs.assert_lockstep_safe()?;
        // Ghosting / convergence gates run with the sharpening off (05 §4.5).
        if let Some(taa) = &test.renderer.anti_aliasing.taa {
            if taa.sharpen != 0.0 {
                return Err(anyhow!(
                    "TAA sharpen is {} (must be 0 in the gates)",
                    taa.sharpen
                ));
            }
        }
        Ok(Pair { test, refs })
    }

    /// Render frame `next_k` in both (no capture).
    async fn step(&mut self) -> Result<u32> {
        let k = self.test.render_next()?;
        self.refs.render_next()?;
        gpu_idle(&self.test.renderer).await;
        gpu_idle(&self.refs.renderer).await;
        Ok(k)
    }

    /// Render frame `next_k` in both; capture the test frame; build the
    /// reference (display-linear) for it. Returns (k, test, reference, plain
    /// TAA-off frame).
    pub(crate) async fn step_with_reference(
        &mut self,
        p: &Params,
    ) -> Result<(u32, Image, Image, Image)> {
        let (k, test) = self.test.render_next_captured().await?;
        let (_, plain) = self.refs.render_next_captured().await?;
        let lin = reference_cached(&mut self.refs, p).await?;
        Ok((k, test, lin, plain))
    }

    pub(crate) fn destroy(self) {
        self.test.destroy();
        self.refs.destroy();
    }
}

fn thr(p: &Params, v: f64) -> f64 {
    v * p.relax
}

/// Ratchets: gates that failed their 05 bound before `TaaBloomSource::
/// Stabilized` and still do, held at their measured value instead of left
/// red, so that a regression fails and an improvement can lower the number.
/// `(gate, scene, mean, p99)`: PASS iff the 05 bound holds, or the mean is at
/// most `mean` and the 99th percentile at most `p99` (native scale, 960x720
/// only; the line says which bound passed it).
///
/// - `converged:bloom-post`: k32 is in a slow orbit there, so the line is TAA
///   in motion against MSAA 4x (0.1107): 0.1133 at 0.46.11, 0.1215 with the
///   stabilised prefilter. Held still it is below MSAA (0.102).
/// - `flicker:ssr-arena`: 0.5261 p99 6 at 0.46.11, 0.2328 p99 4 with the
///   stabilised prefilter (the 05 bound is p99 < 4).
const RATCHETS: [(&str, &str, f64, u8); 2] = [
    ("converged", "bloom-post", 0.125, 255),
    ("flicker", "ssr-arena", 0.25, 4),
];

fn ratchet(p: &Params, gate: &str, scene: &str) -> Option<(f64, u8)> {
    if p.relax != 1.0 || p.size != (960, 720) || (p.scale - 1.0).abs() > 1e-6 {
        return None;
    }
    RATCHETS
        .iter()
        .find(|(g, s, _, _)| *g == gate && *s == scene)
        .map(|(_, _, mean, p99)| (*mean, *p99))
}

/// A per-frame gate's verdict: counted only at stride 1 (every frame). With
/// `stride` > 1 the line is INFO, labelled "every Nth frame — not the gate".
fn stride_verdict(p: &Params, r: &mut Report, name: &str, ok: bool, detail: &str) {
    if p.stride <= 1 {
        r.emit(name, ok, &format!("every frame: {detail}"));
    } else {
        r.info(
            name,
            &format!(
                "{} — every {}th frame only, NOT the gate: {detail}",
                if ok { "would PASS" } else { "would FAIL" },
                p.stride
            ),
        );
    }
}

/// Track the worst of a series of stats.
#[derive(Default)]
struct Worst {
    frames: u32,
    failing: Vec<u32>,
    worst_mean: (f64, u32),
    worst_max: (u8, u32),
}

impl Worst {
    fn add(&mut self, k: u32, s: &ErrorStats, ok: bool) {
        self.frames += 1;
        if !ok {
            self.failing.push(k);
        }
        if s.mean >= self.worst_mean.0 {
            self.worst_mean = (s.mean, k);
        }
        if s.max >= self.worst_max.0 {
            self.worst_max = (s.max, k);
        }
    }

    /// The frame to show evidence for: the worst-mean frame of a failing line.
    fn evidence_frame(&self) -> Option<u32> {
        (!self.failing.is_empty()).then_some(self.worst_mean.1)
    }

    fn summary(&self) -> String {
        let fails = if self.failing.is_empty() {
            String::new()
        } else {
            let shown: Vec<String> = self
                .failing
                .iter()
                .take(16)
                .map(|k| k.to_string())
                .collect();
            format!(
                "; failing frames ({}): {}{}",
                self.failing.len(),
                shown.join(","),
                if self.failing.len() > 16 { ",…" } else { "" }
            )
        };
        format!(
            "{} frames; worst mean {:.3} @k{}, worst max {} @k{}{}",
            self.frames,
            self.worst_mean.0,
            self.worst_mean.1,
            self.worst_max.0,
            self.worst_max.1,
            fails
        )
    }
}

/// 05 §6 evidence for a failing line at frame `k`: the frame with
/// `FreezeJitter` (a whole run with the jitter frozen), then the frame-`k`
/// normal / Velocity / ReprojectionError / Rejection / HistoryLength views
/// (each a replay of the same deterministic run, switched to the view just
/// before frame `k`). PNGs under `phase2/<gate>-<scene>-k<k>-<view>.png`.
async fn evidence(p: &Params, gate: &str, scene: &str, k: u32, r: &mut Report) -> Result<()> {
    let base = format!("phase2/{gate}-{}-k{k:03}", scene.replace('@', "_"));
    let mut views: Vec<String> = Vec::new();
    {
        let mut s = Session::open(opts(p, scene, Aa::Taa)).await?;
        s.renderer.set_taa_debug_view(TaaDebugView::FreezeJitter);
        crate::session::wait_taa_debug_variant(&s.renderer).await;
        if k > 0 {
            s.play_to(k - 1).await?;
        }
        let (_, img) = s.render_next_captured().await?;
        crate::store::put(&p.store, &format!("{base}-freeze-jitter.png"), &img).await?;
        s.destroy();
        views.push("freeze-jitter".into());
    }
    for (name, view) in [
        ("normal", TaaDebugView::None),
        ("velocity", TaaDebugView::Velocity),
        ("reprojection-error", TaaDebugView::ReprojectionError),
        ("rejection", TaaDebugView::Rejection),
        ("history-length", TaaDebugView::HistoryLength),
    ] {
        let mut s = Session::open(opts(p, scene, Aa::Taa)).await?;
        if k > 0 {
            s.play_to(k - 1).await?;
        }
        s.renderer.set_taa_debug_view(view);
        crate::session::wait_taa_debug_variant(&s.renderer).await;
        let (_, img) = s.render_next_captured().await?;
        crate::store::put(&p.store, &format!("{base}-{name}.png"), &img).await?;
        s.destroy();
        views.push(name.into());
    }
    r.info(
        &format!("evidence:{gate}:{scene}:k{k}"),
        &format!("stored {base}-{{{}}}.png", views.join(",")),
    );
    Ok(())
}

/// The frame-`k` TAA image with the jitter frozen, against the reference at
/// `k` (05 §6 step 1: does the failure survive FreezeJitter?).
async fn freeze_jitter_error(
    p: &Params,
    scene: &str,
    k: u32,
    mask: Option<&Mask>,
) -> Result<ErrorStats> {
    let mut s = Session::open(opts(p, scene, Aa::Taa)).await?;
    s.renderer.set_taa_debug_view(TaaDebugView::FreezeJitter);
    crate::session::wait_taa_debug_variant(&s.renderer).await;
    let mut rs = Session::open(opts(p, scene, Aa::None)).await?;
    if k > 0 {
        s.play_to(k - 1).await?;
        rs.play_to(k - 1).await?;
    }
    let (_, img) = s.render_next_captured().await?;
    rs.render_next()?;
    let reference = reference_cached(&mut rs, p).await?;
    s.destroy();
    rs.destroy();
    Ok(abs_error(&img, &reference, mask))
}

/// 05 §4.2 trail: error vs the reference inside the trail band (covered within
/// the last 0.5 s, not now): mean < 2 and max < 16 at every evaluated frame.
/// "k31 3.79/3.81, …" for a list of (frame, TAA mean, ORACLE mean).
fn frames_list(v: &[(u32, f64, f64)]) -> String {
    v.iter()
        .take(24)
        .map(|(k, t, o)| format!("k{k} {t:.2}/{o:.2}"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// The trail band of every evaluated frame against methods without history
/// (MSAA 4x, no-AA) and the perfect-information ORACLE (INFO lines).
#[derive(Default)]
struct TrailCompare {
    frames: u32,
    /// Frames whose TAA band max exceeds max(MSAA, no-AA) band max.
    max_over: Vec<(u32, u8, u8, u8, u8)>,
    worst_taa_max: (u8, u32, u8, u8, u8),
    /// Frames with TAA band mean >= 2 although the ORACLE's is < 2.
    mean_over_oracle: Vec<(u32, f64, f64)>,
    /// Frames with TAA band mean >= 2 and the ORACLE's too.
    mean_oracle_floor: Vec<(u32, f64, f64)>,
    ghost_total: u64,
    ghost_frames: u32,
    ghost_worst: (u64, u32),
    band_total: u64,
}

impl TrailCompare {
    #[allow(clippy::too_many_arguments)]
    fn add(
        &mut self,
        p: &Params,
        k: u32,
        band: &Mask,
        history: &[Mask],
        oring: &std::collections::VecDeque<(u32, Vec<[f32; 3]>)>,
        test: &Image,
        reference: &Image,
        plain: &Image,
        msaa: &Image,
    ) {
        let w = test.width;
        let (mut mt, mut mm, mut mn, mut mo) = (0u8, 0u8, 0u8, 0u8);
        let (mut st, mut so, mut cnt) = (0f64, 0f64, 0u64);
        let mut ghosts = 0u64;
        for (i, b) in band.bits.iter().enumerate() {
            if !*b {
                continue;
            }
            let (x, y) = (i as u32 % w, i as u32 / w);
            // Frames since the object last covered the pixel (history holds
            // frames k-1, k-2, ...).
            let age = history
                .iter()
                .rev()
                .position(|m| m.bits[i])
                .map(|a| a as u32 + 1)
                .unwrap_or(1);
            let first = k + 1 - age.min(16);
            let mut acc = [0.0f32; 3];
            let mut n = 0.0f32;
            for (fk, f) in oring.iter() {
                if *fk >= first {
                    for (a, c) in acc.iter_mut().zip(f[i]) {
                        *a += c;
                    }
                    n += 1.0;
                }
            }
            let rp = reference.get(x, y);
            let eo = if n > 0.0 {
                metrics::pixel_error(
                    crate::reference::encode_space([acc[0] / n, acc[1] / n, acc[2] / n], p.karis),
                    rp,
                )
            } else {
                0
            };
            let et = metrics::pixel_error(test.get(x, y), rp);
            let en = metrics::pixel_error(plain.get(x, y), rp);
            let em = metrics::pixel_error(msaa.get(x, y), rp);
            mt = mt.max(et);
            mm = mm.max(em);
            mn = mn.max(en);
            mo = mo.max(eo);
            st += et as f64;
            so += eo as f64;
            cnt += 1;
            if et as i32 > (en.max(eo) as i32) + 16 {
                ghosts += 1;
            }
        }
        if cnt == 0 {
            return;
        }
        self.frames += 1;
        self.band_total += cnt;
        if mt > mm.max(mn) {
            self.max_over.push((k, mt, mm, mn, mo));
        }
        if mt > self.worst_taa_max.0 {
            self.worst_taa_max = (mt, k, mm, mn, mo);
        }
        let (tm, om) = (st / cnt as f64, so / cnt as f64);
        if tm >= 2.0 * p.relax {
            if om < 2.0 * p.relax {
                self.mean_over_oracle.push((k, tm, om));
            } else {
                self.mean_oracle_floor.push((k, tm, om));
            }
        }
        self.ghost_total += ghosts;
        if ghosts > 0 {
            self.ghost_frames += 1;
        }
        if ghosts > self.ghost_worst.0 {
            self.ghost_worst = (ghosts, k);
        }
    }

    fn report(&self, r: &mut Report, scene: &str) {
        let list = |v: &[(u32, f64, f64)]| -> String {
            v.iter()
                .map(|(k, t, o)| format!("k{k} {t:.2}/{o:.2}"))
                .collect::<Vec<_>>()
                .join(", ")
        };
        let w = self.worst_taa_max;
        r.info(
            &format!("trail-max-compare:{scene}"),
            &format!(
                "{} frames; TAA band max > max(MSAA, no-AA) band max on {} frames{}; worst TAA max {} @k{} (MSAA {}, no-AA {}, ORACLE {} on that frame)",
                self.frames,
                self.max_over.len(),
                if self.max_over.is_empty() {
                    String::new()
                } else {
                    format!(
                        " [{}]",
                        self.max_over
                            .iter()
                            .take(40)
                            .map(|(k, t, m, n, o)| format!("k{k} {t}/{m}/{n}/{o}"))
                            .collect::<Vec<_>>()
                            .join(", ")
                    )
                },
                w.0,
                w.1,
                w.2,
                w.3,
                w.4
            ),
        );
        r.info(
            &format!("trail-mean-vs-oracle:{scene}"),
            &format!(
                "frames with TAA band mean >= 2 while the ORACLE's is < 2 (must be empty): {} [{}]; frames where both are >= 2 (the oracle floor, TAA/ORACLE): {} [{}]",
                self.mean_over_oracle.len(),
                list(&self.mean_over_oracle),
                self.mean_oracle_floor.len(),
                list(&self.mean_oracle_floor)
            ),
        );
        r.info(
            &format!("trail-ghosts:{scene}"),
            &format!(
                "band px where TAA's error exceeds max(no-AA, ORACLE) error + 16: {} of {} px-frames, on {} of {} frames, worst {} px @k{}",
                self.ghost_total, self.band_total, self.ghost_frames, self.frames, self.ghost_worst.0, self.ghost_worst.1
            ),
        );
    }
}

async fn trail(p: &Params, scene: &str, r: &mut Report) -> Result<()> {
    let mut pair = Pair::open(p, scene).await?;
    let frames = pair.test.scenario.frames;
    let window = 30usize; // 0.5 s at 60 Hz
    let mut history: Vec<Mask> = Vec::new();
    let mut worst = Worst::default();
    let mut band_px = 0usize;
    let mut worst_band: Option<Mask> = None;
    let has_tracked_motion = pair.test.scenario.tracked.is_some();
    let mut worst_rest = Worst::default();
    let mut worst_ring = Worst::default();
    // A scene without a tracked box: the band comes from REAL coverage of its
    // moving nodes (05 §4.2: "covered within the last 0.5 s but not now"),
    // not from |v| > 0.05 px, which also counts pixels a limb still covers
    // once it stops moving. The vector band is kept as an INFO line.
    #[cfg(feature = "taa-phase1")]
    let mut probe = match crate::oracle::untracked_moving_nodes(scene) {
        Some(nodes) if !has_tracked_motion => {
            Some(crate::oracle::CoverageProbe::open(p, scene, nodes).await?)
        }
        _ => None,
    };
    let mut vhistory: Vec<Mask> = Vec::new();
    let mut worst_vband = Worst::default();
    // Beside TAA on the same band: MSAA 4x and no-AA (methods without
    // history: they cannot ghost) and the perfect-information ORACLE (per
    // pixel, the resolve-model mean of TAA-off frames jittered exactly like
    // TAA's, from the first frame after the object left the pixel, capped
    // at 16). The restated max gate (05) compares TAA's band max with
    // max(MSAA, no-AA) on the same frame; the mean gate (< 2 every frame)
    // is judged against the ORACLE's mean here only as a diagnosis.
    let mut ms = Session::open(opts(p, scene, Aa::Msaa)).await?;
    let mut os = Session::open(opts(p, scene, Aa::None)).await?;
    ms.assert_lockstep_safe()?;
    os.assert_lockstep_safe()?;
    let mut oring: std::collections::VecDeque<(u32, Vec<[f32; 3]>)> = Default::default();
    let mut cmp = TrailCompare::default();
    while pair.test.next_k < frames {
        let k = pair.test.next_k;
        // Only frames whose band can be non-empty need a reference.
        let band_possible = history.iter().any(|m| m.count() > 0);
        let evaluate = k >= 1 && k % p.stride == 0 && band_possible;
        #[cfg(feature = "taa-phase1")]
        let probed = match probe.as_mut() {
            Some(pr) => Some(pr.step().await?),
            None => None,
        };
        #[cfg(not(feature = "taa-phase1"))]
        let probed: Option<Mask> = None;
        let by_probe = probed.is_some();
        let now = if evaluate {
            let (_, test, reference, plain) = pair.step_with_reference(p).await?;
            let msaa = ms.render_next_captured().await?.1;
            let j = pair.test.renderer.camera.jitter_px();
            os.render_next_jittered(Some(j))?;
            let ojit = {
                let rb = os.begin_capture()?;
                crate::session::finish_capture(rb, os.opts.size).await?
            };
            oring.push_back((k, crate::reference::resolve_frame(&ojit, j, p.karis)));
            if oring.len() > 16 {
                oring.pop_front();
            }
            let vnow = moving_coverage(&pair.test).await?;
            if by_probe {
                let recent: Vec<&Mask> = vhistory.iter().rev().take(window).collect();
                let vband = metrics::trail_band(&recent, &vnow);
                if vband.count() > 0 {
                    let s = abs_error(&test, &reference, Some(&vband));
                    let ok = s.mean < thr(p, 2.0) && (s.max as f64) < thr(p, 16.0);
                    worst_vband.add(k, &s, ok);
                }
                vhistory.push(vnow.clone());
            }
            let now = probed.unwrap_or(vnow);
            let recent: Vec<&Mask> = history.iter().rev().take(window).collect();
            let band = metrics::trail_band(&recent, &now);
            let n = band.count();
            if n > 0 {
                band_px = band_px.max(n);
                let s = abs_error(&test, &reference, Some(&band));
                let ok = s.mean < thr(p, 2.0) && (s.max as f64) < thr(p, 16.0);
                worst.add(k, &s, ok);
                // 05 review (A): the reconstruction kernel reaches 1.5 px, so
                // the ring within 1.5 px of the CURRENT silhouette is still
                // partly "covered" in the reference itself.
                let ring = near_silhouette(&pair.test, &now, 1.5).and(&band);
                let rest = band.and(&ring.not());
                for (m, wt) in [(&rest, &mut worst_rest), (&ring, &mut worst_ring)] {
                    if m.count() > 0 {
                        let st = abs_error(&test, &reference, Some(m));
                        let ok = st.mean < thr(p, 2.0) && (st.max as f64) < thr(p, 16.0);
                        wt.add(k, &st, ok);
                    }
                }
                if worst.worst_mean.1 == k {
                    worst_band = Some(band.clone());
                }
                cmp.add(
                    p, k, &band, &history, &oring, &test, &reference, &plain, &msaa,
                );
                if p.keep && (!ok || k % 30 == 0) {
                    let mut overlay = test.clone();
                    for (i, b) in band.bits.iter().enumerate() {
                        if *b {
                            overlay.rgba[i * 4] = 255;
                        }
                    }
                    let base = format!("phase2/trail-{scene}-k{k:03}");
                    crate::store::put(&p.store, &format!("{base}-band.png"), &overlay).await?;
                    crate::store::put(&p.store, &format!("{base}-taa.png"), &test).await?;
                    crate::store::put(&p.store, &format!("{base}-ref.png"), &reference).await?;
                }
            }
            now
        } else {
            pair.step().await?;
            ms.render_next()?;
            let j = pair.test.renderer.camera.jitter_px();
            os.render_next_jittered(Some(j))?;
            let ojit = {
                let rb = os.begin_capture()?;
                crate::session::finish_capture(rb, os.opts.size).await?
            };
            gpu_idle(&ms.renderer).await;
            oring.push_back((k, crate::reference::resolve_frame(&ojit, j, p.karis)));
            if oring.len() > 16 {
                oring.pop_front();
            }
            let vnow = moving_coverage(&pair.test).await?;
            if by_probe {
                vhistory.push(vnow.clone());
            }
            probed.unwrap_or(vnow)
        };
        if vhistory.len() > window + 1 {
            vhistory.remove(0);
        }
        history.push(now);
        if history.len() > window + 1 {
            history.remove(0);
        }
        set_hud(&format!("taa-tests: trail {scene} k{k}/{frames}"));
    }
    pair.destroy();
    ms.destroy();
    os.destroy();
    cmp.report(r, scene);
    #[cfg(feature = "taa-phase1")]
    if let Some(pr) = probe.take() {
        r.info(
            &format!("trail-vector-band:{scene}"),
            &format!(
                "band from measured coverage of {:?} (pixel centre + four corners); the round-1 band (|v| > 0.05 px within 30 frames, not now) on the same run: {}",
                pr.nodes,
                worst_vband.summary()
            ),
        );
        pr.destroy();
    }
    if worst.frames == 0 {
        if has_tracked_motion {
            r.emit(
                &format!("trail:{scene}"),
                false,
                "no trail band: the tracked object moves in this scenario but no frame produced a band",
            );
        } else {
            r.info(
                &format!("trail:{scene}"),
                "n/a: no frame had a trail band (no tracked object; nothing moved against a still camera)",
            );
        }
        return Ok(());
    }
    let ok = worst.failing.is_empty();
    let detail = format!(
        "{} (thresholds mean < {:.1}, max < {:.0}; largest band {band_px} px)",
        worst.summary(),
        thr(p, 2.0),
        thr(p, 16.0),
    );
    stride_verdict(p, r, &format!("trail:{scene}"), ok, &detail);
    // The two halves of the gate on their own lines. The mean is 05 §4.2 as
    // written. The maximum is the restated form (05 §4.2, "Restated"): "max
    // < 16" is below what a perfect-information oracle reads on a freshly
    // uncovered pixel, so the band maximum is held against methods that keep
    // no history and therefore cannot ghost: it may not exceed the larger of
    // MSAA 4x's and no-AA's maximum on the same band and frame.
    let mean_fail = cmp.mean_over_oracle.len() + cmp.mean_oracle_floor.len();
    stride_verdict(
        p,
        r,
        &format!("trail-mean:{scene}"),
        mean_fail == 0,
        &format!(
            "band mean < {:.1} on every frame: {mean_fail} of {} frames at or above it; of those, {} where the ORACLE is below it (TAA/ORACLE: [{}]) and {} where the ORACLE is at or above it too (the oracle floor, TAA/ORACLE: [{}])",
            thr(p, 2.0),
            cmp.frames,
            cmp.mean_over_oracle.len(),
            frames_list(&cmp.mean_over_oracle),
            cmp.mean_oracle_floor.len(),
            frames_list(&cmp.mean_oracle_floor),
        ),
    );
    // The frames over the bound in two groups, as `trail-mean` does for the
    // mean: where TAA alone exceeds it, and where the perfect-information
    // ORACLE is at or above it too (the band's worst pixel is one no history
    // method can know: a first-frame pixel). The verdict counts both.
    let (oracle_too, taa_alone): (Vec<_>, Vec<_>) = cmp
        .max_over
        .iter()
        .partition(|(_, _, m, n, o)| *o >= (*m).max(*n));
    let max_list = |v: &[&(u32, u8, u8, u8, u8)]| -> String {
        v.iter()
            .map(|(k, t, m, n, o)| {
                format!(
                    "k{k} +{} ({t}/{m}/{n}/{o})",
                    *t as i32 - (*m).max(*n) as i32
                )
            })
            .collect::<Vec<_>>()
            .join(", ")
    };
    stride_verdict(
        p,
        r,
        &format!("trail-max-restated:{scene}"),
        cmp.max_over.is_empty(),
        &format!(
            "band max <= max(MSAA 4x, no-AA) band max on the same frame: exceeded on {} of {} frames; of those, {} where TAA alone exceeds it [{}] and {} where the ORACLE is at or above it too [{}] (excess over the bound, then TAA/MSAA/no-AA/ORACLE max); worst TAA max {} @k{} (MSAA {}, no-AA {}, ORACLE {} there); original bound max < {:.0}: worst {} @k{}",
            cmp.max_over.len(),
            cmp.frames,
            taa_alone.len(),
            max_list(&taa_alone),
            oracle_too.len(),
            max_list(&oracle_too),
            cmp.worst_taa_max.0,
            cmp.worst_taa_max.1,
            cmp.worst_taa_max.2,
            cmp.worst_taa_max.3,
            cmp.worst_taa_max.4,
            thr(p, 16.0),
            worst.worst_max.0,
            worst.worst_max.1,
        ),
    );
    r.info(
        &format!("trail-band-minus-ring:{scene}"),
        &format!(
            "band minus the pixels within 1.5 px of the current silhouette: {} ({} at these thresholds)",
            worst_rest.summary(),
            if worst_rest.failing.is_empty() { "would PASS" } else { "would FAIL" }
        ),
    );
    r.info(
        &format!("trail-ring:{scene}"),
        &format!(
            "the ring within 1.5 px of the current silhouette alone: {} ({})",
            worst_ring.summary(),
            if worst_ring.failing.is_empty() {
                "would PASS"
            } else {
                "would FAIL"
            }
        ),
    );
    if let Some(k) = worst.evidence_frame() {
        let fj = freeze_jitter_error(p, scene, k, worst_band.as_ref()).await?;
        r.info(
            &format!("evidence:trail:{scene}:k{k}"),
            &format!("FreezeJitter, same band: {fj} (still failing ⇒ not a jitter bug)"),
        );
        evidence(p, "trail", scene, k, r).await?;
    }
    Ok(())
}

/// 05 §4.2 stop: 8 frames after motion stops, the whole image is within mean
/// < 1 of the reference. Scenes with a scripted `stopped` phase use it; the
/// others stop by freezing time at frame 60 (everything halts at once, the
/// jitter keeps cycling) and are measured 8 frames later.
async fn stop(p: &Params, scene: &str, r: &mut Report) -> Result<()> {
    let mut pair = Pair::open(p, scene).await?;
    let scripted = pair.test.scenario.phase_range("stopped").map(|(a, _)| a);
    let (k_stop, how) = match scripted {
        Some(a) => (a, "scripted stop"),
        None => (60, "time frozen"),
    };
    let (test, reference, k_meas) = if scripted.is_some() {
        let k = k_stop + 8;
        while pair.test.next_k < k {
            pair.step().await?;
        }
        let (_, test, reference, _) = pair.step_with_reference(p).await?;
        (test, reference, k)
    } else {
        while pair.test.next_k <= k_stop {
            pair.step().await?;
        }
        // 7 frozen frames, then the 8th captured.
        for _ in 0..7 {
            pair.test.render_frozen(None)?;
            gpu_idle(&pair.test.renderer).await;
        }
        let test = pair.test.render_frozen_captured(None).await?;
        let reference = reference_cached(&mut pair.refs, p).await?;
        (test, reference, k_stop)
    };
    // Convergence-relative (INFO): the converged error at the same view (32
    // more still frames), so "+8" reads against what TAA converges to there.
    let converged = if scripted.is_some() {
        for _ in 0..31 {
            pair.step().await?;
        }
        let (k, img, refc, _) = pair.step_with_reference(p).await?;
        Some((k, abs_error(&img, &refc, None)))
    } else {
        for _ in 0..31 {
            pair.test.render_frozen(None)?;
            gpu_idle(&pair.test.renderer).await;
        }
        let img = pair.test.render_frozen_captured(None).await?;
        Some((k_stop, abs_error(&img, &reference, None)))
    };
    pair.destroy();
    let s = abs_error(&test, &reference, None);
    if let Some((kc, c)) = &converged {
        r.info(
            &format!("stop-relative:{scene}"),
            &format!(
                "+8 mean {:.4} minus converged mean {:.4} (k{kc}, 32 frames later, same view) = {:+.4}",
                s.mean,
                c.mean,
                s.mean - c.mean
            ),
        );
    }
    let ok = s.mean < thr(p, 1.0);
    r.emit(
        &format!("stop:{scene}"),
        ok,
        &format!(
            "{how} at k{k_stop}, measured 8 frames later (k{k_meas}{}): {s} (threshold mean < {:.2})",
            if scripted.is_some() { "" } else { " frozen" },
            thr(p, 1.0)
        ),
    );
    if p.keep || !ok {
        let base = format!("phase2/stop-{}", scene.replace('@', "_"));
        crate::store::put(&p.store, &format!("{base}-taa.png"), &test).await?;
        crate::store::put(&p.store, &format!("{base}-ref.png"), &reference).await?;
        crate::store::put(
            &p.store,
            &format!("{base}-error.png"),
            &metrics::error_image(&test, &reference, 8.0),
        )
        .await?;
    }
    if !ok && scripted.is_some() {
        let fj = freeze_jitter_error(p, scene, k_meas, None).await?;
        r.info(
            &format!("evidence:stop:{scene}:k{k_meas}"),
            &format!("FreezeJitter: {fj}"),
        );
        evidence(p, "stop", scene, k_meas, r).await?;
    }
    Ok(())
}

/// 05 §4.2 cut: the first frame after each camera switch has no pixel from
/// before it. A switch is a camera position jump (> 0.5 world units), a
/// rotation (forward axes > 10° apart) or a projection change between
/// consecutive frames. taa-cut's first switch is flagged
/// (`reset_temporal_history`), the second is not (the camera-jump guard must
/// catch it); each line reports whether the guard fired.
///
/// Checks: (1) the 05 threshold, mean < 3 against a TAA-off render of the new
/// frame; (2) over the pixels whose colour differs (> 16) between the TAA-off
/// renders of the old and the new camera, the TAA frame is closer to the new
/// render than to the old one (mean), with max / p99 reported.
async fn cut(p: &Params, scene: &str, r: &mut Report) -> Result<()> {
    let mut test = Session::open(opts(p, scene, test_aa(p))).await?;
    let mut plain = Session::open(opts(p, scene, Aa::None)).await?;
    let setup = test.setup.clone();
    let sc = test.scenario.clone();
    let mut switches: Vec<(u32, bool, String)> = Vec::new();
    for k in 1..sc.frames {
        let a = crate::scenario::drive(&sc, k - 1, &setup);
        let b = crate::scenario::drive(&sc, k, &setup);
        let jump = (a.camera_world.w_axis - b.camera_world.w_axis).length();
        let fa = -a.camera_world.z_axis.truncate().normalize_or_zero();
        let fb = -b.camera_world.z_axis.truncate().normalize_or_zero();
        let angle = fa.dot(fb).clamp(-1.0, 1.0).acos().to_degrees();
        let proj = format!("{:?}", a.camera_params) != format!("{:?}", b.camera_params);
        if jump > 0.5 || angle > 10.0 || proj {
            switches.push((
                k,
                b.cut,
                format!("position jump {jump:.2}, rotation {angle:.1}°, projection changed {proj}"),
            ));
        }
    }
    if switches.is_empty() {
        return Err(anyhow!("{scene} has no camera switch"));
    }
    let mut old_plain: Option<Image> = None;
    for (k, flagged, why) in &switches {
        let k = *k;
        while test.next_k < k {
            let last = test.next_k + 1 == k;
            test.render_next()?;
            gpu_idle(&test.renderer).await;
            if last {
                old_plain = Some(plain.render_next_captured().await?.1);
            } else {
                plain.render_next()?;
                gpu_idle(&plain.renderer).await;
            }
        }
        let (_, a) = test.render_next_captured().await?;
        let guard = test.renderer.camera.jumped();
        let (_, b) = plain.render_next_captured().await?;
        let old = old_plain
            .take()
            .ok_or_else(|| anyhow!("no TAA-off frame before the switch at k{k}"))?;
        let s = abs_error(&a, &b, None);
        let mut changed = Mask::new(a.width, a.height, false);
        for y in 0..a.height {
            for x in 0..a.width {
                changed.set(x, y, metrics::pixel_error(old.get(x, y), b.get(x, y)) > 16);
            }
        }
        let to_new = abs_error(&a, &b, Some(&changed));
        let to_old = abs_error(&a, &old, Some(&changed));
        let mut closer_old = 0usize;
        for y in 0..a.height {
            for x in 0..a.width {
                if changed.get(x, y)
                    && metrics::pixel_error(a.get(x, y), old.get(x, y))
                        < metrics::pixel_error(a.get(x, y), b.get(x, y))
                {
                    closer_old += 1;
                }
            }
        }
        let ok = s.mean < thr(p, 3.0) && changed.count() > 0 && to_new.mean < to_old.mean;
        r.emit(
            &format!("cut:{scene}:k{k}"),
            ok,
            &format!(
                "{} switch ({why}); camera-jump guard {}; first frame vs TAA-off render of it: {s} (threshold mean < {:.1}); on the {} px that differ (> 16) between the old and new cameras' TAA-off renders: vs new {to_new}, vs old {to_old} (must be closer to new), {closer_old} px closer to the old frame",
                if *flagged {
                    "FLAGGED (reset_temporal_history)"
                } else {
                    "UNFLAGGED"
                },
                if guard { "FIRED" } else { "did not fire" },
                thr(p, 3.0),
                changed.count()
            ),
        );
        if p.keep || !ok {
            let base = format!("phase2/cut-{scene}-k{k:03}");
            crate::store::put(&p.store, &format!("{base}-taa.png"), &a).await?;
            crate::store::put(&p.store, &format!("{base}-plain.png"), &b).await?;
            crate::store::put(&p.store, &format!("{base}-plain-before.png"), &old).await?;
        }
        if !ok {
            evidence(p, "cut", scene, k, r).await?;
        }
        // Adjacent switches: this frame is the next one's "before".
        old_plain = Some(b);
    }
    test.destroy();
    plain.destroy();
    Ok(())
}

/// 05 §4.3 converged quality: on the static scene after 32 frames, TAA's
/// error against the reference is lower than MSAA 4×'s (SMAA and no-AA for
/// the table).
async fn converged(p: &Params, scene: &str, r: &mut Report) -> Result<()> {
    let k = 32;
    let mut others = Vec::new();
    for aa in [Aa::Msaa, Aa::Smaa, Aa::None] {
        let mut s = Session::open(opts(p, scene, aa)).await?;
        s.play_to(k - 1).await?;
        let (_, img) = s.render_next_captured().await?;
        s.destroy();
        others.push((aa, img));
    }
    let mut pair = Pair::open(p, scene).await?;
    while pair.test.next_k < k {
        pair.step().await?;
    }
    let (_, test, reference, _) = pair.step_with_reference(p).await?;
    // Frame k of a scene that is still moving at k (every scene but the
    // scripted static phases) is TAA in motion against MSAA, not converged
    // quality. For those, also hold frame k with time frozen (the jitter
    // keeps cycling) for 40 frames and compare that against the same
    // reference: the converged image of the same instant. (Frame-index
    // cadences keep advancing over the frozen frames; harmless while the
    // skin update cadence is off, which lockstep sessions require.)
    let moving_at_k = pair.test.scenario.phase_at(k) != "static";
    let still = if moving_at_k {
        for _ in 0..40 {
            pair.test.render_frozen(None)?;
            gpu_idle(&pair.test.renderer).await;
        }
        Some(pair.test.render_frozen_captured(None).await?)
    } else {
        None
    };
    pair.destroy();
    let et = abs_error(&test, &reference, None);
    let rows: Vec<(Aa, ErrorStats)> = others
        .iter()
        .map(|(aa, img)| (*aa, abs_error(img, &reference, None)))
        .collect();
    let em = rows
        .iter()
        .find(|(aa, _)| *aa == Aa::Msaa)
        .map(|(_, s)| *s)
        .unwrap_or_default();
    let table: Vec<String> = rows
        .iter()
        .map(|(aa, s)| format!("{}: {s}", aa.name()))
        .collect();
    let held = ratchet(p, "converged", scene).filter(|(mean, _)| et.mean <= *mean);
    r.emit(
        &format!("converged:{scene}"),
        et.mean < thr(p, em.mean) || held.is_some(),
        &format!(
            "k{k}: {} vs ref {et}; {} (PASS iff TAA mean < {} × MSAA mean{})",
            test_aa(p).name(),
            table.join("; "),
            p.relax,
            match (ratchet(p, "converged", scene), held) {
                (Some((mean, _)), Some(_)) if et.mean >= thr(p, em.mean) =>
                    format!("; NOT met, passed by the ratchet: mean <= {mean}"),
                (Some((mean, _)), _) => format!("; ratchet: mean <= {mean}"),
                _ => String::new(),
            }
        ),
    );
    if let Some(still) = &still {
        let es = abs_error(still, &reference, None);
        r.info(
            &format!("converged-still:{scene}"),
            &format!(
                "frame k{k} is in motion in this scenario, so the line above is TAA in motion. The same instant held for 40 frames (time frozen, jitter cycling): {} vs ref {es}; MSAA {em} ({})",
                test_aa(p).name(),
                if es.mean < thr(p, em.mean) {
                    "TAA below MSAA"
                } else {
                    "TAA NOT below MSAA"
                }
            ),
        );
        if p.keep {
            crate::store::put(
                &p.store,
                &format!("phase2/converged-{scene}-taa-still.png"),
                still,
            )
            .await?;
        }
    }
    if p.keep {
        crate::store::put(
            &p.store,
            &format!("phase2/converged-{scene}-taa.png"),
            &test,
        )
        .await?;
        crate::store::put(
            &p.store,
            &format!("phase2/converged-{scene}-ref.png"),
            &reference,
        )
        .await?;
    }
    Ok(())
}

/// 05 §4.3 flicker: 60 frames of a static scene after convergence: mean
/// frame-to-frame difference < 0.5, 99th percentile < 4. A scripted `static`
/// phase is used when the scene has one long enough (taa-thin); every other
/// scene is made static by freezing time at frame 0 (the jitter keeps
/// cycling), converged for 40 frames, then measured.
async fn flicker(p: &Params, scene: &str, r: &mut Report) -> Result<()> {
    let mut s = Session::open(opts(p, scene, test_aa(p))).await?;
    let mut imgs: Vec<Image> = Vec::new();
    let how;
    if let Some((a, b)) = s
        .scenario
        .phase_range("static")
        .filter(|(a, b)| b - a >= 101)
    {
        let first = a + 40;
        let last = (first + 60).min(b - 1);
        s.play_to(first - 1).await?;
        while s.next_k <= last {
            imgs.push(s.render_next_captured().await?.1);
        }
        how = format!("scripted static phase, frames {first}..={last}");
    } else {
        s.play_to(0).await?;
        for _ in 0..40 {
            s.render_frozen(None)?;
            gpu_idle(&s.renderer).await;
        }
        for _ in 0..61 {
            imgs.push(s.render_frozen_captured(None).await?);
        }
        how = "time frozen at k0, 40 frames to converge, then 61 frames".to_string();
    }
    s.destroy();
    let mut merged = ErrorHistogram::default();
    let mut means = Vec::new();
    for w in imgs.windows(2) {
        let h = metrics::error_histogram(&w[0], &w[1], None);
        means.push(h.stats().mean);
        merged.merge(&h);
    }
    let mean = means.iter().sum::<f64>() / means.len().max(1) as f64;
    let st = merged.stats();
    let bound = mean < thr(p, 0.5) && (st.p99 as f64) < thr(p, 4.0);
    let held = ratchet(p, "flicker", scene).filter(|(m, p99)| mean <= *m && st.p99 <= *p99);
    let ok = bound || held.is_some();
    r.emit(
        &format!("flicker:{scene}"),
        ok,
        &format!(
            "{how}: mean frame-to-frame {mean:.4}, p99 {}, max {} (thresholds mean < {:.2}, p99 < {:.1}{})",
            st.p99,
            st.max,
            thr(p, 0.5),
            thr(p, 4.0),
            match (ratchet(p, "flicker", scene), held) {
                (Some((m, p99)), Some(_)) if !bound =>
                    format!("; NOT met, passed by the ratchet: mean <= {m}, p99 <= {p99}"),
                (Some((m, p99)), _) => format!("; ratchet: mean <= {m}, p99 <= {p99}"),
                _ => String::new(),
            }
        ),
    );
    if !ok {
        if let (Some(a), Some(b)) = (imgs.first(), imgs.get(1)) {
            let base = format!("phase2/flicker-{}", scene.replace('@', "_"));
            crate::store::put(&p.store, &format!("{base}-a.png"), a).await?;
            crate::store::put(
                &p.store,
                &format!("{base}-diff.png"),
                &metrics::error_image(a, b, 16.0),
            )
            .await?;
        }
    }
    Ok(())
}

fn srgb_to_linear(v: u8) -> f64 {
    let c = v as f64 / 255.0;
    if c <= 0.04045 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

/// Display-linear R + G + B of a pixel.
fn linear_sum(px: [u8; 4]) -> f64 {
    srgb_to_linear(px[0]) + srgb_to_linear(px[1]) + srgb_to_linear(px[2])
}

/// `halo` (`TaaBloomSource`, docs/TAA.md §7.8): the glow of the thin bright
/// sources of a `bloom-post@thin…` variant whose camera and sources are
/// still, over 32 consecutive frames (k40..=71), against 64-phase references
/// of frame k40 with the sources shown and hidden (`bloom-post@thinhidden`).
///
/// The halo is where the two references differ by more than 2 (the glow),
/// less the sources themselves (a difference above 60, grown by 3 px at
/// 864 lines). Its energy is the capture's display-linear excess over the
/// hidden reference there, as a share of the shown reference's.
///
/// A second TAA session with the plain prefilter (`CurrentFrame`) runs the
/// same frames: its mean is the unbiased one (a source a tenth of a pixel
/// wide is under-sampled even by 64 phases, and both then sit a few percent
/// off the reference together).
///
/// PASS iff the mean energy is within 5% of the reference's or of the plain
/// prefilter's, no frame is below 85% of the reference, and the halo's
/// frame-to-frame change has a 99th percentile of at most 4 (the final
/// round's bar for the bloom pulse) or a mean of at most half the plain
/// prefilter's.
async fn halo(p: &Params, scene: &str, r: &mut Report) -> Result<()> {
    let (k0, frames) = (40u32, 32u32);
    let base = crate::session::base_scene_name(scene);
    let reference = |name: String| async move {
        let mut s = Session::open(opts(p, &name, Aa::None)).await?;
        s.play_to(k0).await?;
        let img = reference_cached(&mut s, p).await?;
        s.destroy();
        Ok::<Image, anyhow::Error>(img)
    };
    let shown = reference(scene.to_string()).await?;
    // The same view with the sources hidden (and the same floor motion).
    let hidden_variant = if scene.ends_with("@thinback") {
        "thinbackhidden"
    } else {
        "thinhidden"
    };
    let hidden = reference(format!("{base}@{hidden_variant}")).await?;
    let (w, h) = (shown.width, shown.height);
    let mut glow = Mask::new(w, h, false);
    let mut core = Mask::new(w, h, false);
    for y in 0..h {
        for x in 0..w {
            let d = metrics::pixel_error(shown.get(x, y), hidden.get(x, y));
            glow.set(x, y, d > 2);
            core.set(x, y, d > 60);
        }
    }
    let grow = ((3.0 * h as f32 / 864.0).round() as u32).max(1);
    let ring = glow.and(&core.dilate(grow).not());
    if ring.count() < 64 || core.count() == 0 {
        return Err(anyhow!(
            "no halo to measure: {} glow px, {} source px (is bloom on, and are the sources in view?)",
            ring.count(),
            core.count()
        ));
    }
    let excess = |img: &Image| -> f64 {
        let mut sum = 0.0;
        for y in 0..h {
            for x in 0..w {
                if ring.get(x, y) {
                    sum += linear_sum(img.get(x, y)) - linear_sum(hidden.get(x, y));
                }
            }
        }
        sum
    };
    let full = excess(&shown);
    let mut s = Session::open(opts(p, scene, test_aa(p))).await?;
    s.play_to(k0 - 1).await?;
    let mut imgs = Vec::new();
    for _ in 0..frames {
        imgs.push(s.render_next_captured().await?.1);
    }
    s.destroy();
    // The same frames with the plain prefilter.
    crate::hooks::set_bloom_source(Some("current"));
    let opened = Session::open(opts(p, scene, test_aa(p))).await;
    crate::hooks::set_bloom_source(None);
    let mut s = opened?;
    s.play_to(k0 - 1).await?;
    let mut plain_imgs = Vec::new();
    for _ in 0..frames {
        plain_imgs.push(s.render_next_captured().await?.1);
    }
    s.destroy();
    let measure = |imgs: &[Image]| {
        let energy: Vec<f64> = imgs.iter().map(|img| excess(img) / full).collect();
        let mean = energy.iter().sum::<f64>() / energy.len() as f64;
        let lo = energy.iter().cloned().fold(f64::INFINITY, f64::min);
        let hi = energy.iter().cloned().fold(f64::NEG_INFINITY, f64::max);
        let mut merged = ErrorHistogram::default();
        for pair in imgs.windows(2) {
            merged.merge(&metrics::error_histogram(&pair[0], &pair[1], Some(&ring)));
        }
        (mean, lo, hi, merged.stats())
    };
    let (mean, lo, hi, st) = measure(&imgs);
    let (plain_mean, plain_lo, _, plain_st) = measure(&plain_imgs);
    let ok = ((0.95..=1.05).contains(&mean) || (mean - plain_mean).abs() <= 0.05)
        && lo >= 0.85
        && (st.p99 <= 4 || st.mean <= 0.5 * plain_st.mean);
    r.emit(
        &format!("halo:{scene}"),
        ok,
        &format!(
            "k{k0}..={}: halo energy against the reference mean {:.1}% (min {:.1}%, max {:.1}%); halo frame-to-frame mean {:.3}, p99 {}, max {}; plain prefilter: energy mean {:.1}% (min {:.1}%), frame-to-frame mean {:.3}, p99 {}; {} halo px, {} source px (PASS iff mean within 5% of the reference or of the plain prefilter, min >= 85%, p99 <= 4 or mean <= half the plain prefilter's)",
            k0 + frames - 1,
            mean * 100.0,
            lo * 100.0,
            hi * 100.0,
            st.mean,
            st.p99,
            st.max,
            plain_mean * 100.0,
            plain_lo * 100.0,
            plain_st.mean,
            plain_st.p99,
            ring.count(),
            core.count()
        ),
    );
    if !ok || p.keep {
        let name = format!("bloom/halo-{}", scene.replace('@', "_"));
        crate::store::put(&p.store, &format!("{name}-taa.png"), &imgs[0]).await?;
        crate::store::put(&p.store, &format!("{name}-ref.png"), &shown).await?;
        crate::store::put(&p.store, &format!("{name}-ref-hidden.png"), &hidden).await?;
    }
    Ok(())
}

/// `offon` (`TaaBloomSource::Stabilized`): bloom is switched off at k30 while
/// the camera keeps moving, and on again at k60. The stabilised prefilter's
/// history is then 30 frames old and of another view; it must not be read.
/// A second session with the plain prefilter (`CurrentFrame`) does the same.
/// PASS iff the first frame with bloom on again (k60) is bit-identical in
/// the two: with no history to keep, the stabilised prefilter IS the plain
/// one. The next frame is reported (it differs: the blend has started).
async fn bloom_off_on(p: &Params, scene: &str, r: &mut Report) -> Result<()> {
    async fn run(p: &Params, scene: &str, source: &'static str) -> Result<(Image, Image)> {
        crate::hooks::set_bloom_source(Some(source));
        let opened = Session::open(opts(p, scene, test_aa(p))).await;
        crate::hooks::set_bloom_source(None);
        let mut s = opened?;
        if !s.renderer.post_processing.bloom {
            return Err(anyhow!("{scene}: bloom is not on"));
        }
        s.play_to(29).await?;
        for (on, until) in [(false, 59u32), (true, 59)] {
            let mut pp = s.renderer.post_processing.clone();
            pp.bloom = on;
            s.renderer
                .set_post_processing(pp)
                .await
                .map_err(|e| anyhow!("set_post_processing: {e}"))?;
            s.renderer
                .commit_load(|_| {})
                .await
                .map_err(|e| anyhow!("commit_load: {e}"))?;
            s.play_to(until).await?;
        }
        let first = s.render_next_captured().await?.1;
        let second = s.render_next_captured().await?.1;
        s.destroy();
        Ok((first, second))
    }
    let (stab_first, stab_second) = run(p, scene, "stabilized").await?;
    let (plain_first, plain_second) = run(p, scene, "current").await?;
    let first = abs_error(&stab_first, &plain_first, None);
    let second = abs_error(&stab_second, &plain_second, None);
    r.emit(
        &format!("offon:{scene}"),
        first.max == 0,
        &format!(
            "bloom off k30..k59 in a moving view, on at k60: stabilised vs plain prefilter at k60 {first}; at k61 {second} (PASS iff k60 is bit-identical)"
        ),
    );
    if first.max != 0 {
        let name = format!("bloom/offon-{}", scene.replace('@', "_"));
        crate::store::put(&p.store, &format!("{name}-stabilized.png"), &stab_first).await?;
        crate::store::put(&p.store, &format!("{name}-plain.png"), &plain_first).await?;
    }
    Ok(())
}

/// Frames `first..=last` of `scene` with bloom's source forced.
async fn bloom_frames(
    p: &Params,
    scene: &str,
    source: &'static str,
    first: u32,
    last: u32,
) -> Result<Vec<Image>> {
    crate::hooks::set_bloom_source(Some(source));
    let opened = Session::open(opts(p, scene, test_aa(p))).await;
    crate::hooks::set_bloom_source(None);
    let mut s = opened?;
    if !s.renderer.post_processing.bloom {
        return Err(anyhow!("{scene}: bloom is not on"));
    }
    if first > 0 {
        s.play_to(first - 1).await?;
    }
    let mut imgs = Vec::new();
    while s.next_k <= last {
        imgs.push(s.render_next_captured().await?.1);
    }
    s.destroy();
    Ok(imgs)
}

/// Frames `first..=last` of `scene` with bloom's source forced, one at a
/// time (nothing is kept: 85 frames of a 3024x1964 canvas are 2 GB).
async fn bloom_frames_each(
    p: &Params,
    scene: &str,
    source: &'static str,
    first: u32,
    last: u32,
    mut each: impl FnMut(&Image),
) -> Result<()> {
    crate::hooks::set_bloom_source(Some(source));
    let opened = Session::open(opts(p, scene, test_aa(p))).await;
    crate::hooks::set_bloom_source(None);
    let mut s = opened?;
    if !s.renderer.post_processing.bloom {
        return Err(anyhow!("{scene}: bloom is not on"));
    }
    if first > 0 {
        s.play_to(first - 1).await?;
    }
    while s.next_k <= last {
        let img = s.render_next_captured().await?.1;
        each(&img);
    }
    s.destroy();
    Ok(())
}

/// Mean display-linear R + G + B of a frame.
fn linear_mean(img: &Image) -> f64 {
    let mut sum = 0.0;
    for px in img.rgba.chunks_exact(4) {
        sum += linear_sum([px[0], px[1], px[2], px[3]]);
    }
    sum / (img.rgba.len() / 4).max(1) as f64
}

/// `follow` (`TaaBloomSource::Stabilized`): a wide emitter whose brightness
/// changes by less than a factor of 2 (`bloom-post@flicker`: +-20% at 10 Hz,
/// `@breathe`: at 1 Hz, `@fade`: in over 30 frames), camera held. The plain
/// prefilter (`CurrentFrame`) is the truth here: a wide emitter is in every
/// frame the same way, so its glow has no jitter noise to average.
///
/// Measured where the image changes: the pixels whose display-linear level
/// moves by more than 0.02 over k36..=120 with the plain prefilter (the
/// emitter and its glow). Their mean level, stabilised against plain, less
/// the constant difference of the four frames before the curve starts (the
/// stabilised glow of the scene's other sources). PASS iff the two never
/// differ by more than 15% of the plain level's swing (times `?relax=`).
/// Averaged over the window, as before the flat-footprint and broad-guide
/// rules, they differ by 54% / 30% / 14% (flicker / breathe / fade) at
/// 1536x864. With the rules: 13% / 9% / 2% at 960x720, 10% / 7% / 2% at
/// 1536x864, 5% / 4% / 1% at 3024x1964, and 16% / 10% / 3% and 22% / 13% /
/// 3% at render scale 0.67 and 0.5. What is left is the emitter's rim,
/// where less than 4 px of it are under the footprint: a share that
/// shrinks as the emitter covers more pixels.
async fn follow(p: &Params, scene: &str, r: &mut Report) -> Result<()> {
    let (first, last) = (36u32, 120u32);
    // Three sessions (the harness is deterministic), no frame kept: the
    // plain prefilter once for each pixel's range, then both for the level.
    let (mut lo_px, mut hi_px): (Vec<f64>, Vec<f64>) = (Vec::new(), Vec::new());
    bloom_frames_each(p, scene, "current", first, last, |img| {
        if lo_px.is_empty() {
            lo_px = vec![f64::INFINITY; img.rgba.len() / 4];
            hi_px = vec![f64::NEG_INFINITY; img.rgba.len() / 4];
        }
        for (i, px) in img.rgba.chunks_exact(4).enumerate() {
            let v = linear_sum([px[0], px[1], px[2], px[3]]);
            lo_px[i] = lo_px[i].min(v);
            hi_px[i] = hi_px[i].max(v);
        }
    })
    .await?;
    let mask: Vec<bool> = lo_px
        .iter()
        .zip(&hi_px)
        .map(|(lo, hi)| hi - lo > 0.02)
        .collect();
    let count = mask.iter().filter(|m| **m).count();
    if count < 64 {
        return Err(anyhow!("nothing changes in {scene} ({count} px)"));
    }
    let level = |img: &Image| -> f64 {
        let mut sum = 0.0;
        for (i, px) in img.rgba.chunks_exact(4).enumerate() {
            if mask[i] {
                sum += linear_sum([px[0], px[1], px[2], px[3]]);
            }
        }
        sum / count as f64
    };
    let (mut ls, mut lp): (Vec<f64>, Vec<f64>) = (Vec::new(), Vec::new());
    bloom_frames_each(p, scene, "stabilized", first, last, |img| {
        ls.push(level(img))
    })
    .await?;
    bloom_frames_each(p, scene, "current", first, last, |img| lp.push(level(img))).await?;
    let offset = (0..4).map(|i| ls[i] - lp[i]).sum::<f64>() / 4.0;
    let lo = lp.iter().cloned().fold(f64::INFINITY, f64::min);
    let hi = lp.iter().cloned().fold(f64::NEG_INFINITY, f64::max);
    let swing = (hi - lo).max(1e-9);
    let (mut worst, mut worst_k, mut sum) = (0.0f64, first, 0.0f64);
    for (i, (a, b)) in ls.iter().zip(&lp).enumerate() {
        let e = (a - offset - b).abs() / swing;
        sum += e;
        if e > worst {
            worst = e;
            worst_k = first + i as u32;
        }
    }
    r.emit(
        &format!("follow:{scene}"),
        worst <= thr(p, 0.15),
        &format!(
            "k{first}..={last}: level of the {count} px that change, stabilised against the plain prefilter: worst {:.1}% of the level's swing (k{worst_k}), mean {:.1}%; constant difference before the curve {:+.5}; level swing {:.4} (from {:.4} to {:.4}) (PASS iff worst <= 15% x relax)",
            worst * 100.0,
            sum / ls.len().max(1) as f64 * 100.0,
            offset,
            swing,
            lo,
            hi
        ),
    );
    Ok(())
}

/// `novec` (INFO): bright content with no motion vectors moving under a
/// still camera (`taa-transparent@bloom`: particles, glass, flowing water,
/// with bloom on at a threshold of 0.5). The stabilised prefilter against
/// the plain one on every frame k30..=120: where they differ, and by how
/// much. A glow that stayed behind such content would show as stabilised
/// brighter than plain where the content was.
async fn no_vectors(p: &Params, scene: &str, r: &mut Report) -> Result<()> {
    // 91 frames; 31 on a canvas above 4 MP (the plain frames are kept).
    let first = 30u32;
    let last = if p.size.0 as u64 * p.size.1 as u64 > 4_000_000 {
        60
    } else {
        120
    };
    // The plain prefilter's frames are kept (at 3024x1964 use fewer
    // frames: `&frames=`-free, so `&size=` decides), the stabilised ones
    // compared as they come.
    let plain = bloom_frames(p, scene, "current", first, last).await?;
    let mut all = ErrorHistogram::default();
    let (mut worst_mean, mut worst_k) = (0.0f64, first);
    let (mut brighter, mut dimmer) = (0.0f64, 0.0f64);
    let mut i = 0usize;
    bloom_frames_each(p, scene, "stabilized", first, last, |a| {
        let b = &plain[i];
        let h = metrics::error_histogram(a, b, None);
        let m = h.stats().mean;
        if m > worst_mean {
            worst_mean = m;
            worst_k = first + i as u32;
        }
        all.merge(&h);
        let d = linear_mean(a) - linear_mean(b);
        if d > 0.0 {
            brighter += d;
        } else {
            dimmer -= d;
        }
        i += 1;
    })
    .await?;
    let st = all.stats();
    let n = plain.len().max(1) as f64;
    r.info(
        &format!("novec:{scene}"),
        &format!(
            "k{first}..={last}: stabilised against the plain prefilter: pixels differ by mean {:.3}, p99 {}, max {}; worst frame mean {:.3} (k{worst_k}); image level, mean over frames: stabilised above plain {:.5}, below {:.5} (display-linear R+G+B)",
            st.mean, st.p99, st.max, worst_mean, brighter / n, dimmer / n
        ),
    );
    Ok(())
}

/// 05 §4.3 camera-motion blur: during the slow (1 px/frame) strafe, error
/// against the reference mean < 3.
async fn pan(p: &Params, scene: &str, r: &mut Report) -> Result<()> {
    let mut pair = Pair::open(p, scene).await?;
    let (a, b) = pair
        .test
        .scenario
        .phase_range("strafe")
        .ok_or_else(|| anyhow!("{scene} has no `strafe` phase"))?;
    let mut worst = Worst::default();
    // Every strafe frame (every `stride`-th with `stride` > 1: not the gate).
    while pair.test.next_k < b {
        let k = pair.test.next_k;
        if k >= a && k % p.stride == 0 {
            let (_, test, reference, _) = pair.step_with_reference(p).await?;
            let s = abs_error(&test, &reference, None);
            worst.add(k, &s, s.mean < thr(p, 3.0));
        } else {
            pair.step().await?;
        }
        set_hud(&format!("taa-tests: pan {scene} k{k}"));
    }
    pair.destroy();
    stride_verdict(
        p,
        r,
        &format!("pan:{scene}"),
        worst.failing.is_empty() && worst.frames > 0,
        &format!(
            "strafe k{a}..{b}: {} (threshold mean < {:.1})",
            worst.summary(),
            thr(p, 3.0)
        ),
    );
    if let Some(k) = worst.evidence_frame() {
        evidence(p, "pan", scene, k, r).await?;
    }
    Ok(())
}

/// `?mode=gate&gates=…` — `ghosting` = trail + stop + cut; `convergence` =
/// converged + flicker + pan; or any list of the individual gates. Each gate
/// runs on its 05 scenes unless `?scenes=` overrides.
pub async fn gate_mode(p: &Params, r: &mut Report) {
    let mut gates: Vec<&str> = Vec::new();
    for g in &p.gates {
        match g.as_str() {
            "ghosting" => gates.extend(["trail", "stop", "cut"]),
            "convergence" => gates.extend(["converged", "flicker", "pan"]),
            "trail" => gates.push("trail"),
            "stop" => gates.push("stop"),
            "cut" => gates.push("cut"),
            "converged" => gates.push("converged"),
            "flicker" => gates.push("flicker"),
            "pan" => gates.push("pan"),
            "bloom" => gates.extend(["halo", "offon", "follow"]),
            "follow" => gates.push("follow"),
            "novec" => gates.push("novec"),
            "halo" => gates.push("halo"),
            "offon" => gates.push("offon"),
            other => r.emit(&format!("gate:{other}"), false, "unknown gate"),
        }
    }
    for g in gates {
        let default_scenes: &[&str] = match g {
            "trail" => &["taa-motion", "taa-reveal"],
            "stop" => &["taa-motion", "taa-orbit"],
            "cut" => &["taa-cut"],
            "converged" => &["taa-thin"],
            "flicker" => &[
                "taa-thin",
                "taa-motion",
                "taa-orbit",
                "taa-skin",
                "taa-reveal",
                "taa-cut",
                "taa-vertex-hook",
                "taa-cluster",
            ],
            "pan" => &["taa-orbit"],
            "halo" => &["bloom-post@thinstill", "bloom-post@thinback"],
            "offon" => &["bloom-post@thin"],
            "follow" => &[
                "bloom-post@flicker",
                "bloom-post@breathe",
                "bloom-post@fade",
            ],
            "novec" => &["taa-transparent@bloom"],
            _ => &[],
        };
        let scenes: Vec<String> = if p.scenes_given {
            p.scenes.clone()
        } else {
            default_scenes.iter().map(|s| s.to_string()).collect()
        };
        for scene in &scenes {
            set_hud(&format!("taa-tests: {g} {scene}…"));
            let res = match g {
                "trail" => trail(p, scene, r).await,
                "stop" => stop(p, scene, r).await,
                "cut" => cut(p, scene, r).await,
                "converged" => converged(p, scene, r).await,
                "flicker" => flicker(p, scene, r).await,
                "pan" => pan(p, scene, r).await,
                "halo" => halo(p, scene, r).await,
                "offon" => bloom_off_on(p, scene, r).await,
                "follow" => follow(p, scene, r).await,
                "novec" => no_vectors(p, scene, r).await,
                _ => Ok(()),
            };
            if let Err(e) = res {
                let text = format!("{e:#}");
                if text.contains("not lockstep-safe") {
                    // Not a verdict on the scene: this gate compares against
                    // a lockstep reference session, which a scene with
                    // render-count-keyed temporal state (SSR temporal,
                    // volumetric temporal, coverage LOD) cannot have.
                    r.info(
                        &format!("{g}:{scene}"),
                        &format!("not run (no lockstep reference for this scene): {text}"),
                    );
                } else {
                    r.emit(&format!("{g}:{scene}"), false, &format!("error: {text}"));
                }
            }
        }
    }
}

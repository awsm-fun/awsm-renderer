//! Static WGSL validation of the rendered material shaders, via `naga`.
//!
//! `shader_completeness` only checks `<base>_get_material(` calls; it does NOT
//! catch the general "templated code calls a function the gated includes no
//! longer define" hazard that the include-gating work introduces. Those breaks otherwise
//! surface only at pipeline-compile time in a real browser — and the
//! Custom-only benchmark never exercises the first-party PBR/Toon/Unlit/Flipbook
//! kernels at all.
//!
//! These tests render each material template and run it through naga's WGSL
//! front-end + validator (Capabilities::all, so storage textures / texture
//! arrays / etc. are permitted). naga is a proxy for Chrome's Tint, not
//! identical — but it reliably catches undefined-function / undefined-type /
//! type-mismatch errors, which is exactly the Phase-4 regression class. Runs
//! natively under `cargo test`, no GPU.

#![cfg(test)]

use awsm_renderer_materials::MaterialShaderId;

use crate::dynamic_materials::{BucketEntry, ShadingBase};
use crate::render_passes::effects::shader::cache_key::{
    AtmospherePhase, BloomPhase, ShaderCacheKeyEffects,
};
use crate::render_passes::effects::shader::template::ShaderTemplateEffects;
use crate::render_passes::material_decal::shader::cache_key::ShaderCacheKeyMaterialDecal;
use crate::render_passes::material_decal::shader::template::ShaderTemplateMaterialDecal;
use crate::render_passes::material_opaque::shader::cache_key::{
    DynamicShaderInfo, ShaderCacheKeyMaterialOpaque,
};
use crate::render_passes::material_opaque::shader::template::ShaderTemplateMaterialOpaque;
use crate::render_passes::material_transparent::shader::cache_key::{
    PrepassRole, ShaderCacheKeyMaterialTransparent,
};
use crate::render_passes::material_transparent::shader::template::ShaderTemplateMaterialTransparent;
use crate::render_passes::shared::material::cache_key::ShaderMaterialVertexAttributes;

/// Parse + validate `src` with naga; panic with a readable error on failure.
/// A compute shader must also fit the storage-buffer limit (render pipelines
/// are held to it stage by stage in `wgsl_layout_tests`).
fn naga_validate(src: &str, label: &str) {
    let module = match naga::front::wgsl::parse_str(src) {
        Ok(m) => m,
        Err(e) => panic!(
            "{label}: naga WGSL PARSE failed:\n{}",
            e.emit_to_string(src)
        ),
    };
    let mut validator = naga::valid::Validator::new(
        naga::valid::ValidationFlags::all(),
        naga::valid::Capabilities::all(),
    );
    if let Err(e) = validator.validate(&module) {
        panic!(
            "{label}: naga WGSL VALIDATION failed:\n{}",
            e.emit_to_string(src)
        );
    }
    let compute = |e: &naga::EntryPoint| e.stage == naga::ShaderStage::Compute;
    if module.entry_points.iter().any(compute) {
        let count = module
            .global_variables
            .iter()
            .filter(|(_, v)| matches!(v.space, naga::AddressSpace::Storage { .. }))
            .count() as u32;
        let max = crate::wgsl_layout_tests::MAX_STORAGE_BUFFERS;
        assert!(
            count <= max,
            "{label}: {count} storage buffers, limit {max}"
        );
    }
}

fn first_party_key(
    shader_id: MaterialShaderId,
    base: ShadingBase,
    owns_skybox: bool,
    msaa: Option<u32>,
    mipmaps: bool,
) -> ShaderCacheKeyMaterialOpaque {
    first_party_key_prep(shader_id, base, owns_skybox, msaa, mipmaps)
}

// Prep is unconditional now, so this is identical to `first_party_key`; kept as
// a named alias for the prep-read test sites that document intent.
fn first_party_key_prep(
    shader_id: MaterialShaderId,
    base: ShadingBase,
    owns_skybox: bool,
    msaa: Option<u32>,
    mipmaps: bool,
) -> ShaderCacheKeyMaterialOpaque {
    ShaderCacheKeyMaterialOpaque {
        write_ssr_descriptor: false,
        reverse_z: false,
        texture_pool_arrays_len: 1,
        texture_pool_samplers_len: 1,
        msaa_sample_count: msaa,
        mipmaps,
        max_shadow_casters: 4,
        sscs_enabled: false,
        sscs_step_count: 16,
        shader_id,
        base,
        owns_skybox,
        pbr_features: awsm_renderer_materials::pbr::PbrFeatures::default().bits(),
        dispatch_hash: 0,
        dynamic_shader: None,
        bucket_entries: crate::dynamic_materials::first_party_bucket_entries(),
    }
}

fn custom_key(
    includes: awsm_renderer_materials::ShaderIncludes,
    msaa: Option<u32>,
    mipmaps: bool,
) -> ShaderCacheKeyMaterialOpaque {
    let dyn_id = MaterialShaderId::from_dynamic_raw(MaterialShaderId::DYNAMIC_START);
    let mut bucket_entries = crate::dynamic_materials::first_party_bucket_entries();
    bucket_entries.push(BucketEntry {
        shader_id: dyn_id,
        base: ShadingBase::Custom,
        pbr_features: awsm_renderer_materials::pbr::PbrFeatures::default().bits(),
        name: "noise".to_string(),
    });
    ShaderCacheKeyMaterialOpaque {
        write_ssr_descriptor: false,
        reverse_z: false,
        texture_pool_arrays_len: 1,
        texture_pool_samplers_len: 1,
        msaa_sample_count: msaa,
        mipmaps,
        max_shadow_casters: 4,
        sscs_enabled: false,
        sscs_step_count: 16,
        shader_id: dyn_id,
        base: ShadingBase::Custom,
        owns_skybox: false,
        pbr_features: awsm_renderer_materials::pbr::PbrFeatures::default().bits(),
        dispatch_hash: 1,
        dynamic_shader: Some(DynamicShaderInfo {
            wgsl_alpha: None,
            shader_includes: includes,
            struct_decl: "struct MaterialData { _pad: u32, };".to_string(),
            loader_decl:
                "fn material_data_load(byte_offset: u32) -> MaterialData { return MaterialData(0u); }"
                    .to_string(),
            // Reads only world_normal/position (always provided) — declares no
            // includes, so it exercises the leanest Custom kernel.
            wgsl_fragment: "return OpaqueShadingOutput(input.world_normal * 0.5 + 0.5, 1.0);"
                .to_string(),
        }),
        bucket_entries,
    }
}

fn render(key: &ShaderCacheKeyMaterialOpaque, label: &str) -> String {
    ShaderTemplateMaterialOpaque::try_from(key)
        .unwrap_or_else(|e| panic!("{label}: template build failed: {e:?}"))
        .into_source()
        .unwrap_or_else(|e| panic!("{label}: render failed: {e:?}"))
}

const CONFIGS: [(Option<u32>, bool); 3] = [(None, true), (None, false), (Some(4), true)];

#[test]
fn sscs_enabled_shaders_validate() {
    // Every other validation test renders the SSCS-OFF variant (sscs_available is
    // false → `apply_sscs` compiles to `return 1.0`). This one exercises the
    // SSCS-ON path: the compile-time `{{ sscs_step_count }}` march bound and the
    // `sscs_params` uniform reads must produce valid WGSL across step counts
    // (incl. the clamped-minimum 1) for both prep and opaque.
    use crate::render_passes::material_prep::shader::cache_key::ShaderCacheKeyMaterialPrep;
    use crate::render_passes::material_prep::shader::template::ShaderTemplateMaterialPrep;

    for step_count in [1u32, 8, 32] {
        for msaa in [None, Some(4u32)] {
            // Prep owns the punctual + directional `apply_sscs` call sites.
            let label = format!("sscs-on prep step={step_count} msaa={msaa:?}");
            let src = ShaderTemplateMaterialPrep::try_from(&ShaderCacheKeyMaterialPrep {
                msaa_sample_count: msaa,
                max_shadow_casters: 4,
                sscs_enabled: true,
                sscs_step_count: step_count,
                reverse_z: false,
                velocity: false,
                half_res_shadows: false,
            })
            .unwrap_or_else(|e| panic!("{label}: template build failed: {e:?}"))
            .into_source()
            .unwrap_or_else(|e| panic!("{label}: render failed: {e:?}"));
            naga_validate(&src, &label);
            assert!(
                src.contains("sscs_params"),
                "{label}: SSCS-on body should read the sscs_params uniform"
            );

            // Opaque (first-party PBR bucket) with SSCS enabled.
            let label = format!("sscs-on opaque step={step_count} msaa={msaa:?}");
            let mut key =
                first_party_key(MaterialShaderId::PBR, ShadingBase::Pbr, false, msaa, false);
            key.sscs_enabled = true;
            key.sscs_step_count = step_count;
            naga_validate(&render(&key, &label), &label);
        }
    }
}

#[test]
fn reverse_z_shadow_shaders_validate() {
    // 003 stage 7: the shared shadow receiver
    // (`shared_wgsl/shadow/bind_groups.wgsl`) grew `{% if reverse_z %}` arms —
    // cube-face NDC.z reconstruction, ref-depth bias directions, PCSS blocker
    // tests + penumbra math, and the EVSM remap. Every other validation test
    // renders `reverse_z: false`, so without this test a syntax/type error in
    // a reverse arm would only surface at pipeline compile in a real browser.
    use crate::render_passes::material_prep::shader::cache_key::ShaderCacheKeyMaterialPrep;
    use crate::render_passes::material_prep::shader::template::ShaderTemplateMaterialPrep;

    // The forward/reverse cube-face NDC.z formulas — exactly one must be
    // compiled in, matching the writer projection the convention builds.
    const CUBE_NDC_FORWARD: &str =
        "(range / (range - near)) * (1.0 - near / max(view_depth, near))";
    const CUBE_NDC_REVERSE: &str =
        "(near / (range - near)) * (range / max(view_depth, near) - 1.0)";

    for msaa in [None, Some(4u32)] {
        // Prep owns the shadow-sampling call sites (SSCS on to compile that
        // branch's reverse-z sentinel too).
        let label = format!("reverse-z prep msaa={msaa:?}");
        let src = ShaderTemplateMaterialPrep::try_from(&ShaderCacheKeyMaterialPrep {
            msaa_sample_count: msaa,
            max_shadow_casters: 4,
            sscs_enabled: true,
            sscs_step_count: 16,
            reverse_z: true,
            velocity: false,
            half_res_shadows: false,
        })
        .unwrap_or_else(|e| panic!("{label}: template build failed: {e:?}"))
        .into_source()
        .unwrap_or_else(|e| panic!("{label}: render failed: {e:?}"));
        naga_validate(&src, &label);
        assert!(
            src.contains(CUBE_NDC_REVERSE) && !src.contains(CUBE_NDC_FORWARD),
            "{label}: reverse-z module must compile the REVERSE cube NDC.z arm only"
        );

        // Opaque + transparent compile the same shared receiver include.
        let mut key = first_party_key(MaterialShaderId::PBR, ShadingBase::Pbr, false, msaa, false);
        key.reverse_z = true;
        let label = format!("reverse-z opaque msaa={msaa:?}");
        naga_validate(&render(&key, &label), &label);

        let mut tkey = transparent_first_party_key(ShadingBase::Pbr, msaa);
        tkey.reverse_z = true;
        let label = format!("reverse-z transparent msaa={msaa:?}");
        let src = ShaderTemplateMaterialTransparent::try_from(&tkey)
            .unwrap_or_else(|e| panic!("{label}: template build failed: {e:?}"))
            .into_source()
            .unwrap_or_else(|e| panic!("{label}: render failed: {e:?}"));
        naga_validate(&src, &label);
    }

    // Forward stays forward: the default-off path must keep the forward arm.
    let label = "forward-z prep (control)";
    let src = ShaderTemplateMaterialPrep::try_from(&ShaderCacheKeyMaterialPrep {
        msaa_sample_count: None,
        max_shadow_casters: 4,
        sscs_enabled: false,
        sscs_step_count: 16,
        reverse_z: false,
        velocity: false,
        half_res_shadows: false,
    })
    .unwrap_or_else(|e| panic!("{label}: template build failed: {e:?}"))
    .into_source()
    .unwrap_or_else(|e| panic!("{label}: render failed: {e:?}"));
    assert!(
        src.contains(CUBE_NDC_FORWARD) && !src.contains(CUBE_NDC_REVERSE),
        "{label}: forward module must compile the FORWARD cube NDC.z arm only"
    );
}

#[test]
fn secondary_maps_shaders_validate_and_gate() {
    // On: the full opaque PBR shader with the secondary-maps feature bit
    // must render, naga-validate, and contain the secondary sampling code
    // in BOTH AA configs (primary kernel and edge_resolve share the module).
    let feat = awsm_renderer_materials::pbr::PbrFeatures {
        secondary_maps: true,
        ..Default::default()
    };
    for (msaa, mips) in CONFIGS {
        let label = format!("opaque/pbr+secondary msaa={msaa:?} mips={mips}");
        let mut key = first_party_key(MaterialShaderId::PBR, ShadingBase::Pbr, false, msaa, mips);
        key.pbr_features = feat.bits();
        let src = render(&key, &label);
        naga_validate(&src, &label);
        assert!(
            src.contains("pbr_material_load_secondary_maps"),
            "{label}: secondary-maps loader must be emitted"
        );
        // Off: the SAMPLING/BLEND code is compile-time stripped — non-users
        // compile none of it. (The decode helper in the materials-crate WGSL
        // fragment is ungated dead code naga strips at pipeline time, so it
        // is deliberately not asserted here.)
        let key_off = first_party_key(MaterialShaderId::PBR, ShadingBase::Pbr, false, msaa, mips);
        let src_off = render(&key_off, &label);
        assert!(
            !src_off.contains("_pbr_overlay_scalar")
                && !src_off.contains("secondary.base_color_tex_info"),
            "{label}: absent secondary maps must be compile-time stripped"
        );
    }
}

/// The kernels the specialization policies compile: for the default
/// (`ExpensiveFeatures`) and for `LobesOnly`, the always-compiled set alone,
/// plus each other feature on its own and all of them together. They must
/// render and validate in every AA config, carry the code of what the policy
/// compiles into every kernel, and leave out every other feature the
/// material set does not ask for.
#[test]
fn policy_kernels_validate() {
    use awsm_renderer_materials::pbr::{PbrFeatures, PbrSpecialization};
    const EMISSIVE_STRENGTH: &str =
        "pbr_material_load_emissive_strength(material.emissive_strength_index)";
    const VERTEX_COLOR: &str = "material.vertex_color_info_index != 0u";
    // What the feature gates in `PbrMaterialColor(...)` emit when on (a line
    // that starts with a template tag loses its indentation).
    const IOR_ON: &str = "\nior,";
    const SPECULAR_ON: &str = "\nspecular_factor,";
    const TRANSMISSION_ON: &str = "\ntransmission_factor,";
    const VOLUME_ON: &str = "\nvolume_thickness,";
    const DISPERSION_ON: &str = "\ndispersion,";
    let features: [(&str, fn(&mut PbrFeatures)); 10] = [
        ("specular", |f| f.specular = true),
        ("transmission", |f| f.transmission = true),
        ("volume", |f| f.volume = true),
        ("dispersion", |f| f.dispersion = true),
        ("diffuse_transmission", |f| f.diffuse_transmission = true),
        ("clearcoat", |f| f.clearcoat = true),
        ("sheen", |f| f.sheen = true),
        ("anisotropy", |f| f.anisotropy = true),
        ("iridescence", |f| f.iridescence = true),
        ("secondary_maps", |f| f.secondary_maps = true),
    ];
    for policy in [
        PbrSpecialization::ExpensiveFeatures,
        PbrSpecialization::LobesOnly,
    ] {
        let mut sets: Vec<(String, PbrFeatures)> = vec![(
            "bare".to_string(),
            policy.kernel_features(PbrFeatures::default()),
        )];
        let mut every = PbrFeatures::default();
        for (name, set) in features {
            let mut material = PbrFeatures::default();
            set(&mut material);
            set(&mut every);
            sets.push((name.to_string(), policy.kernel_features(material)));
        }
        sets.push(("every".to_string(), policy.kernel_features(every)));

        let lobes_only = policy == PbrSpecialization::LobesOnly;
        for (name, features) in &sets {
            for (msaa, mips) in CONFIGS {
                let label = format!("opaque/pbr {policy:?} {name} msaa={msaa:?} mips={mips}");
                let mut key =
                    first_party_key(MaterialShaderId::PBR, ShadingBase::Pbr, false, msaa, mips);
                key.pbr_features = features.bits();
                let src = render(&key, &label);
                naga_validate(&src, &label);
                // The free features are compiled in under both policies...
                assert!(
                    src.contains(EMISSIVE_STRENGTH),
                    "{label}: emissive strength must be read from the material"
                );
                assert!(
                    src.contains(VERTEX_COLOR),
                    "{label}: the vertex-colour multiply must be present and guarded by the material's index"
                );
                assert!(
                    src.contains(IOR_ON),
                    "{label}: IOR must be read from the material"
                );
                // ...the four that are neutral but not free in every kernel
                // under `LobesOnly`, and only where the material has them by
                // default (carried unused they cost GPU time)...
                for (what, needle, has) in [
                    ("specular", SPECULAR_ON, features.specular),
                    ("transmission", TRANSMISSION_ON, features.transmission),
                    ("volume", VOLUME_ON, features.volume),
                    ("dispersion", DISPERSION_ON, features.dispersion),
                ] {
                    assert_eq!(
                        src.contains(needle),
                        lobes_only || has,
                        "{label}: {what} must follow the policy"
                    );
                }
                // ...and a lobe only where the material set asks for it.
                assert_eq!(
                    src.contains("pbr_material_load_secondary_maps(material.secondary_maps_index)"),
                    features.secondary_maps,
                    "{label}: secondary maps must follow the feature set"
                );
            }
        }
    }

    // The bare material under `EveryFeature`: nothing is added, so its
    // kernel has none of the free features' code either.
    let bare = PbrSpecialization::EveryFeature.kernel_features(PbrFeatures::default());
    for (msaa, mips) in CONFIGS {
        let label = format!("opaque/pbr every-feature bare msaa={msaa:?} mips={mips}");
        let mut key = first_party_key(MaterialShaderId::PBR, ShadingBase::Pbr, false, msaa, mips);
        key.pbr_features = bare.bits();
        let src = render(&key, &label);
        assert!(
            !src.contains(EMISSIVE_STRENGTH)
                && !src.contains(VERTEX_COLOR)
                && !src.contains(IOR_ON),
            "{label}: a bare kernel compiles no free-feature code under EveryFeature"
        );
    }
}

/// classify-dispatch-row: the classify pass lays each bucket's indirect
/// dispatch out in rows of `CLASSIFY_DISPATCH_ROW` tiles, because one
/// dimension cannot count more than `maxComputeWorkgroupsPerDimension`
/// (65,535) and an indirect dispatch over the limit is silently skipped. The
/// kernels must find their tile with the SAME row length, bound the lookup by
/// the bucket's tile count (the last row is partial), and never go back to
/// indexing by `workgroup_id.x` alone.
#[test]
fn classify_dispatch_rows_agree_between_classify_and_kernels() {
    fn row_const(src: &str, label: &str) -> u32 {
        let at = src
            .find("const CLASSIFY_DISPATCH_ROW: u32 = ")
            .unwrap_or_else(|| panic!("{label}: no CLASSIFY_DISPATCH_ROW"));
        let rest = &src[at + "const CLASSIFY_DISPATCH_ROW: u32 = ".len()..];
        rest[..rest.find('u').expect("u32 literal")]
            .parse()
            .expect("row length")
    }

    let mut rows = Vec::new();
    for (msaa, mips) in CONFIGS {
        for (base, id, skybox) in [
            (ShadingBase::Pbr, MaterialShaderId::PBR, false),
            (ShadingBase::Pbr, MaterialShaderId::PBR, true),
        ] {
            let label = format!("opaque skybox={skybox} msaa={msaa:?} mips={mips}");
            let src = render(&first_party_key(id, base, skybox, msaa, mips), &label);
            let row = row_const(&src, &label);
            assert!(
                (1..=65_535).contains(&row),
                "{label}: a dispatch row must fit one dispatch dimension"
            );
            assert!(
                src.contains("wg_id.y * CLASSIFY_DISPATCH_ROW + wg_id.x"),
                "{label}: the kernel must find its tile by row and column"
            );
            assert!(
                src.contains("].w, classify_buckets.bucket_capacity)"),
                "{label}: the tile lookup must be bounded by the bucket's tile count"
            );
            assert!(
                !src.contains("classify_buckets.tiles[bucket_offset + wg_id.x]"),
                "{label}: indexing tiles by workgroup_id.x alone caps a bucket at 65,535 tiles"
            );
            rows.push(row);
        }
    }
    for (msaa, emit) in [(None, false), (Some(4u32), true)] {
        let label = format!("classify msaa={msaa:?} emit={emit}");
        let src = render_classify(msaa, emit, &label);
        naga_validate(&src, &label);
        assert!(
            src.contains("idx / CLASSIFY_DISPATCH_ROW + 1u"),
            "{label}: classify must count dispatch rows"
        );
        rows.push(row_const(&src, &label));
    }
    assert!(
        rows.windows(2).all(|pair| pair[0] == pair[1]),
        "classify and the kernels must agree on the row length: {rows:?}"
    );
}

#[test]
fn first_party_opaque_shaders_validate() {
    let bases = [
        (MaterialShaderId::PBR, ShadingBase::Pbr, false, "pbr"),
        (MaterialShaderId::UNLIT, ShadingBase::Unlit, false, "unlit"),
        (MaterialShaderId::TOON, ShadingBase::Toon, false, "toon"),
        (
            MaterialShaderId::FLIPBOOK,
            ShadingBase::Flipbook,
            false,
            "flipbook",
        ),
        (MaterialShaderId::SKYBOX, ShadingBase::Pbr, true, "skybox"),
    ];
    for (id, base, owns_skybox, name) in bases {
        for (msaa, mips) in CONFIGS {
            let label = format!("opaque/{name} msaa={msaa:?} mips={mips}");
            let src = render(&first_party_key(id, base, owns_skybox, msaa, mips), &label);
            naga_validate(&src, &label);
            // Compile invariant (David): a module carries ONLY the entry points
            // its AA config dispatches. Non-MSAA → `cs_opaque` (render() path);
            // MSAA → `cs_shade` (render_shade), NEVER `cs_opaque`. naga only checks
            // the module compiles, not that the requested entry point exists; a
            // missing one fails at pipeline-create on a real GPU (it's how the
            // skybox writer's `fn main` slipped through the 1024 unification until
            // model-tests caught it). So assert the RIGHT kernel per config + the
            // ABSENCE of the cross-AA kernel.
            if msaa.is_some() {
                assert!(
                    src.contains("fn cs_shade(")
                        // The skybox writer keeps its edge pixels in cs_shade.
                        && src.contains("fn cs_shade_edge(") != owns_skybox
                        && !src.contains("fn cs_opaque("),
                    "{label}: MSAA opaque module must define `fn cs_shade`, plus \
                     `fn cs_shade_edge` unless it owns the skybox, and NOT `fn cs_opaque`"
                );
            } else {
                assert!(
                    src.contains("fn cs_opaque(") && !src.contains("fn cs_shade("),
                    "{label}: non-MSAA opaque module must define `fn cs_opaque` and NOT `fn cs_shade`"
                );
            }
        }
    }
}

#[test]
fn ssr_ibl_suppression_gated_on_descriptor_axis() {
    // Mirror-correctness (SSR feature B): when the opaque module writes the
    // SSR reflection descriptor (`write_ssr_descriptor` — true exactly when
    // SSR is enabled), the shared `brdf_pbr.wgsl` must suppress the IBL
    // SPECULAR term for low-spread surfaces (SSR supplies the reflection —
    // trace hit or skybox env fallback — so adding prefiltered-env specular
    // would double-count the environment). When the axis is OFF, the module
    // must not reference the suppression at all (SSR-off builds stay
    // byte-identical). The `ssr-spread-gate` tag marks every copy of the
    // shared 0.15 constant (resolve / temporal / brdf_pbr).
    // The mask is in it, or ssr_mask=0 mirrors that SSR no longer covers lose
    // their IBL specular (black-mirror bug). The reflectivity is not: both
    // sides carry it already, and weak reflections would count nearly twice.
    const SUPPRESSION_TERM: &str = "let ssr_ibl_keep = 1.0 - clamp(color.ssr_mask, 0.0, 1.0) \
         * (1.0 - smoothstep(SSR_SPREAD_GATE, SSR_SPREAD_CUTOFF, ssr_spread));";
    for (msaa, mips) in CONFIGS {
        // ON: PBR opaque with the descriptor axis set.
        let mut key = first_party_key(MaterialShaderId::PBR, ShadingBase::Pbr, false, msaa, mips);
        key.write_ssr_descriptor = true;
        let label = format!("opaque/pbr ssr-descriptor msaa={msaa:?} mips={mips}");
        let src = render(&key, &label);
        naga_validate(&src, &label);
        assert!(
            src.contains("ssr-spread-gate"),
            "{label}: write_ssr_descriptor module must carry the `ssr-spread-gate` \
             IBL-specular suppression"
        );
        assert!(
            src.split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .contains(SUPPRESSION_TERM),
            "{label}: write_ssr_descriptor module must compute the exact suppression term \
             `{SUPPRESSION_TERM}`"
        );
        assert!(
            src.contains("* ssr_ibl_keep"),
            "{label}: the IBL specular term must be scaled by `ssr_ibl_keep`"
        );
        // The descriptor store must be present too (the axis' original job) —
        // and its reflectivity must be scaled by the writing material's MSAA
        // sample coverage (comment-pinned in compute.wgsl): an un-scaled
        // single-sample descriptor makes the SSR composite add all-or-nothing
        // reflection along silhouettes, visibly undoing MSAA.
        assert!(
            src.contains("textureStore(reflection_descriptor_tex"),
            "{label}: write_ssr_descriptor module must store the reflection descriptor"
        );
        assert!(
            src.contains("fn ssr_descriptor_coverage(coords: vec2<i32>, mat_offset: u32) -> f32 {")
                && src.contains("vec4<f32>(ssr_reflectivity * ssr_cov, ssr_spread)"),
            "{label}: descriptor reflectivity must be scaled by the material's \
             MSAA sample coverage (ssr_descriptor_coverage)"
        );
        // The descriptor and the IBL specular term must weigh the environment
        // with the same function, or switching SSR on changes how bright a
        // surface is. The mask scales the finished value: masking F0 alone
        // does nothing at grazing angles.
        assert!(
            src.contains("reflectivity * clamp(color.ssr_mask, 0.0, 1.0),")
                && src.contains("var reflectivity = pbr_env_reflectivity(")
                && src.contains("let specular = prefiltered * env_reflectivity * ssr_ibl_keep;")
                && src.contains("let env_reflectivity = pbr_env_reflectivity("),
            "{label}: the reflection descriptor and the IBL specular term must share \
             pbr_env_reflectivity, and the descriptor must be scaled by ssr_mask"
        );

        // OFF: the identical key without the axis must not reference any of it.
        let off_key = first_party_key(MaterialShaderId::PBR, ShadingBase::Pbr, false, msaa, mips);
        let off_label = format!("opaque/pbr no-ssr msaa={msaa:?} mips={mips}");
        let off = render(&off_key, &off_label);
        assert!(
            !off.contains("ssr-spread-gate") && !off.contains("ssr_ibl_keep"),
            "{off_label}: SSR-off module must NOT reference the IBL suppression \
             (byte-identical SSR-off builds)"
        );
    }

    // Transparent surfaces never write the descriptor — their brdf include
    // must never carry the suppression, SSR on or off.
    let tkey = transparent_first_party_key(ShadingBase::Pbr, None);
    let tsrc = ShaderTemplateMaterialTransparent::try_from(&tkey)
        .expect("transparent template builds")
        .into_source()
        .expect("transparent renders");
    assert!(
        !tsrc.contains("ssr-spread-gate") && !tsrc.contains("ssr_ibl_keep"),
        "transparent/pbr must NOT compile the SSR IBL suppression (no descriptor writes)"
    );
}

#[test]
fn toon_shader_is_banded_and_gated() {
    // §19 regression guard: `first_party_opaque_shaders_validate` proves Toon
    // COMPILES, but not that it still cel-SHADES. A refactor could drop the
    // banding and toon would silently render like smooth PBR (and still validate).
    // Assert the assembled Toon module carries the banded shading branch AND its
    // quantizer; and that a non-Toon base (Unlit) does NOT invoke the toon branch.
    let toon = render(
        &first_party_key(
            MaterialShaderId::TOON,
            ShadingBase::Toon,
            false,
            None,
            false,
        ),
        "opaque/toon",
    );
    assert!(
        toon.contains("compute_toon_lit_color"),
        "toon base lost its shading branch (compute_toon_lit_color)"
    );
    assert!(
        toon.contains("fn toon_quantize"),
        "toon lost its cel-shading BANDING (toon_quantize) — would render smooth"
    );
    assert!(
        toon.contains("floor("),
        "toon banding quantizer (floor) missing"
    );

    // The toon shading branch is base-gated: a non-Toon base must not call it.
    let unlit = render(
        &first_party_key(
            MaterialShaderId::UNLIT,
            ShadingBase::Unlit,
            false,
            None,
            false,
        ),
        "opaque/unlit",
    );
    assert!(
        !unlit.contains("compute_toon_lit_color"),
        "non-Toon (Unlit) base wrongly assembled the toon shading branch"
    );
}

#[test]
fn unified_shade_opaque_shaders_validate() {
    // U1 (`docs/plans/unified-edge-shading.md`): under MSAA the opaque module
    // emits the merged `cs_shade` entry point (interior sample-0 → opaque_tex +
    // edge per-sample → accumulator) + the `edge_id_tex` group(3) binding it
    // reads. naga-validate it across every base (incl SKYBOX + Custom) × mips
    // on/off — cs_shade is MSAA-only (there are no edges otherwise), so only the
    // MSAA config carries it. Prep is unconditional (the opaque path is
    // prep-only), so there is no prep on/off axis. Asserts the entry point
    // exists (the dispatch selects it by name → pipeline-create would fail on
    // GPU if absent) and that the cs_opaque entry point still coexists (the
    // no-MSAA interior path).
    let bases = [
        (MaterialShaderId::PBR, ShadingBase::Pbr, false, "pbr"),
        (MaterialShaderId::UNLIT, ShadingBase::Unlit, false, "unlit"),
        (MaterialShaderId::TOON, ShadingBase::Toon, false, "toon"),
        (
            MaterialShaderId::FLIPBOOK,
            ShadingBase::Flipbook,
            false,
            "flipbook",
        ),
        (MaterialShaderId::SKYBOX, ShadingBase::Pbr, true, "skybox"),
    ];
    for (id, base, owns_skybox, name) in bases {
        for mips in [false, true] {
            let key = first_party_key_prep(id, base, owns_skybox, Some(4), mips);
            let label = format!("opaque-unified/{name} msaa=4 mips={mips}");
            let src = render(&key, &label);
            naga_validate(&src, &label);
            assert!(
                src.contains("fn cs_shade("),
                "{label}: unified opaque module missing `fn cs_shade` entry point \
                 (dispatch requests it → pipeline-create would fail on GPU)"
            );
            // Invariant (A2): under MSAA the module is cs_shade ONLY — no
            // `cs_opaque` (the no-MSAA interior entry is never compiled here).
            assert!(
                !src.contains("fn cs_opaque("),
                "{label}: MSAA module must NOT carry `fn cs_opaque` (cross-AA code)"
            );
            // The edge-id texture binding cs_shade reads must be declared.
            assert!(
                src.contains("var edge_id_tex: texture_storage_2d<r32uint, read>"),
                "{label}: unified module missing the read-only `edge_id_tex` binding"
            );
        }
    }

    // Custom (dynamic) base under MSAA + unified — exercises the cs_shade
    // dynamic-wrapper arm (custom_shade_dynamic from both interior + edge).
    for mips in [false, true] {
        let key = custom_key(
            awsm_renderer_materials::ShaderIncludes::all(),
            Some(4),
            mips,
        );
        let label = format!("opaque-unified/custom msaa=4 mips={mips}");
        let src = render(&key, &label);
        naga_validate(&src, &label);
        assert!(
            src.contains("fn cs_shade("),
            "{label}: unified Custom module missing `fn cs_shade`"
        );
    }
}

#[test]
fn custom_material_ibl_include_validates() {
    // D1: a custom material that opts into the `ibl` include can call
    // `sample_ibl(...)` and the assembled Custom kernel must validate (the helper
    // references the always-bound IBL cubemaps/LUT + `get_lights_info`). Without
    // the include the symbol is undefined → this guards the wiring.
    use awsm_renderer_materials::ShaderIncludes;
    for (msaa, mips) in CONFIGS {
        let mut key = custom_key(ShaderIncludes::IBL, msaa, mips);
        key.dynamic_shader.as_mut().unwrap().wgsl_fragment =
            "let ibl = sample_ibl(vec3<f32>(0.8, 0.8, 0.8), input.world_normal, \
             input.surface_to_camera, 0.3, 0.0); return OpaqueShadingOutput(ibl, 1.0);"
                .to_string();
        let label = format!("opaque/custom ibl msaa={msaa:?} mips={mips}");
        let src = render(&key, &label);
        naga_validate(&src, &label);
        assert!(
            src.contains("fn sample_ibl("),
            "{label}: `ibl` include did not emit sample_ibl"
        );
    }
}

#[test]
fn custom_material_normal_map_include_validates() {
    // D1-normalmap: a custom material that opts into `normal_map` can call
    // `apply_normal_map(...)` / `material_tbn(...)` over the always-present
    // world_tangent/world_bitangent/world_normal fields, and the assembled Custom
    // kernel must validate. Without the include the symbols are undefined → guards
    // both the include wiring AND that the OpaqueShadingInput tangent fields exist.
    use awsm_renderer_materials::ShaderIncludes;
    for (msaa, mips) in CONFIGS {
        let mut key = custom_key(ShaderIncludes::NORMAL_MAP, msaa, mips);
        key.dynamic_shader.as_mut().unwrap().wgsl_fragment =
            "let n = apply_normal_map(input, vec3<f32>(0.6, 0.5, 0.9)); \
             let _tbn = material_tbn(input); return OpaqueShadingOutput(n * 0.5 + 0.5, 1.0);"
                .to_string();
        let label = format!("opaque/custom normal_map msaa={msaa:?} mips={mips}");
        let src = render(&key, &label);
        naga_validate(&src, &label);
        assert!(
            src.contains("fn apply_normal_map("),
            "{label}: `normal_map` include did not emit apply_normal_map"
        );
    }
}

#[test]
fn opaque_prep_read_variant_validates() {
    // Plan B (stage 2b): the prep-read opaque variant (prep enabled + MSAA
    // off) must compile, and `texture_uv()` / `vertex_color()` must read the
    // prep array textures via `textureLoad` instead of recomputing from the
    // geometry pool. PBR exercises both helpers. Mirrors
    // `first_party_opaque_shaders_validate`'s helper, kept minimal.
    // mips OFF: the gradient mipmap path (`get_uv_derivatives`) is the one
    // remaining first-party caller of `_texture_uv_per_vertex` (UV gradients
    // are recomputed, never materialized — Plan B decision #2), so the
    // recompute-helper drop is observable only on the no-mips PBR variant.
    let key = first_party_key_prep(
        MaterialShaderId::PBR,
        ShadingBase::Pbr,
        false,
        None,  // no MSAA → prep_read = true
        false, // no mips → no get_uv_derivatives caller of _texture_uv_per_vertex
    );
    let src = render(&key, "opaque/pbr prep_read");
    naga_validate(&src, "opaque/pbr prep_read");
    assert!(
        src.contains("fn cs_opaque("),
        "prep_read opaque module missing `fn cs_opaque`"
    );
    // The prep-materialized array textures must be both declared and read.
    assert!(
        src.contains("textureLoad(prep_uv,"),
        "prep_read opaque module should `textureLoad(prep_uv, ...)` in texture_uv()"
    );
    assert!(
        src.contains("textureLoad(prep_vcolor,"),
        "prep_read opaque module should `textureLoad(prep_vcolor, ...)` in vertex_color()"
    );
    // How many layers they have depends on the meshes (`PrepSets`), so the
    // shader asks. And while no mesh has colors there is only one texel.
    for texture in ["prep_uv", "prep_vcolor"] {
        assert!(
            src.contains(&format!("textureNumLayers({texture}) - 1u")),
            "prep_read opaque module should keep the set index within {texture}'s layers"
        );
    }
    assert!(
        src.contains("textureDimensions(prep_vcolor) - 1u"),
        "vertex_color() should keep the coordinates within prep_vcolor"
    );
    // The geometry-pool recompute helpers must NOT be emitted (the size win).
    assert!(
        !src.contains("fn _texture_uv_per_vertex("),
        "prep_read opaque module should drop the `_texture_uv_per_vertex` recompute helper"
    );
    assert!(
        !src.contains("fn _vertex_color_per_vertex("),
        "prep_read opaque module should drop the `_vertex_color_per_vertex` recompute helper"
    );
}

#[test]
fn opaque_shadow_from_buffer_variant_validates() {
    // Plan B (stage 4): the PBR opaque kernel (prep is unconditional) + MSAA off
    // reads the prep pass's per-pixel shadow-visibility buffer instead of
    // sampling shadow maps inline. Assert it (a) validates, (b) reads
    // `prep_shadow_visibility` via textureLoad, and (c) DROPS the inline
    // `sample_shadow_directional` definition (the ~50 KB win). The prep-OFF
    // controls are gone — the opaque path is prep-only now. Mirrors
    // `opaque_prep_read_variant_validates`.
    let prep_key = first_party_key_prep(
        MaterialShaderId::PBR,
        ShadingBase::Pbr,
        false,
        None, // no MSAA → prep_read = true → shadow_from_buffer = true (PBR lights)
        true,
    );
    let src = render(&prep_key, "opaque/pbr shadow_from_buffer");
    naga_validate(&src, "opaque/pbr shadow_from_buffer");
    assert!(
        src.contains("fn cs_opaque("),
        "shadow_from_buffer opaque module missing `fn cs_opaque`"
    );
    // (b) reads the prep shadow buffer.
    assert!(
        src.contains("textureLoad(prep_shadow_visibility"),
        "shadow_from_buffer opaque module should `textureLoad(prep_shadow_visibility, ...)`"
    );
    assert!(
        src.contains("var prep_shadow_visibility: texture_2d_array<f32>")
            || src.contains("prep_shadow_visibility: texture_2d_array<f32>"),
        "shadow_from_buffer opaque module should declare `prep_shadow_visibility` (binding 26)"
    );
    // (c) the inline shadow sampler is dropped (the size win).
    assert!(
        !src.contains("fn sample_shadow_directional"),
        "shadow_from_buffer opaque module should DROP `fn sample_shadow_directional` (the inline sampler)"
    );
    // Nor is there a runtime choice of shadow source left in the light walk:
    // with nothing sampling inline, its dead arm cost 0.64 ms a frame (M1 Max,
    // 1920x1435, 17 lights).
    assert!(
        !src.contains("g_prep_ctx.mode == PREP_MODE_PRIMARY || g_prep_ctx.mode == PREP_MODE_EDGE"),
        "shadow_from_buffer opaque module must not test the prep mode in the light walk"
    );
    // (d) the cascade-debug overlay SURVIVES the drop: it's a shading-time
    // colour op reading only the always-bound shadow uniforms, emitted
    // ungated (outside the `needs_shadow_sampling` block). Regression guard
    // for `debug_cascade_colors` producing zero pixel change — the overlay
    // used to sit inside the sampling block, so prep-only opaque (which is
    // ALL opaque) compiled it out.
    assert!(
        src.contains("fn debug_cascade_tint("),
        "shadow_from_buffer opaque module must KEEP `fn debug_cascade_tint` (cascade-debug overlay)"
    );
    assert!(
        src.contains("color = debug_cascade_tint("),
        "shadow_from_buffer opaque module must CALL the cascade-debug overlay from apply_lighting"
    );

    // Control 2 (stage 5b-shadow): MSAA on ⇒ cs_opaque (PRIMARY) reads
    // the full-screen prep buffer AND cs_edge (EDGE) reads the compact
    // per-edge-sample buffer — so NOTHING inline-samples shadows, and the inline
    // `sample_shadow_directional` DROPS from the MSAA module (the MSAA analog of
    // stage 4's no-MSAA win). The recompute UV/vcolor helpers STAY (cs_edge still
    // recomputes attributes — 5b-attrs deferred).
    let msaa_key = first_party_key_prep(
        MaterialShaderId::PBR,
        ShadingBase::Pbr,
        false,
        Some(4), // MSAA on → prep_present = true, needs_shadow_sampling = false (5b)
        true,
    );
    let msaa_src = render(&msaa_key, "opaque/pbr prep-on msaa4");
    naga_validate(&msaa_src, "opaque/pbr prep-on msaa4");
    // (5b-shadow) The inline sampler is DROPPED under MSAA+prep — the ~50 KB win.
    assert!(
        !msaa_src.contains("fn sample_shadow_directional"),
        "MSAA+prep PBR opaque must DROP inline `fn sample_shadow_directional` (5b: cs_edge reads the compact edge-shadow buffer)"
    );
    // The cascade-debug overlay survives the 5b drop too (same guard as the
    // no-MSAA (d) assert above).
    assert!(
        msaa_src.contains("fn debug_cascade_tint(")
            && msaa_src.contains("color = debug_cascade_tint("),
        "MSAA+prep PBR opaque must KEEP + CALL `debug_cascade_tint` (cascade-debug overlay)"
    );
    // cs_opaque (PRIMARY) reads the full-screen buffer; cs_edge (EDGE) reads the
    // compact per-edge-sample buffer. Both reads must be present.
    assert!(
        msaa_src.contains("textureLoad(prep_shadow_visibility"),
        "MSAA+prep PBR opaque cs_opaque (PRIMARY) must READ the full-screen prep shadow buffer"
    );
    assert!(
        msaa_src.contains("textureLoad(prep_edge_shadow"),
        "MSAA+prep PBR opaque cs_edge (EDGE) must READ the compact per-edge-sample shadow buffer"
    );
    assert!(
        msaa_src.contains("var prep_edge_shadow: texture_2d_array<f32>")
            || msaa_src.contains("prep_edge_shadow: texture_2d_array<f32>"),
        "MSAA+prep PBR opaque must declare `prep_edge_shadow` (binding 27)"
    );
    // The shared PrepReadContext mode-select must carry the EDGE arm (the
    // abstraction that lets cs_opaque read PRIMARY while cs_edge reads EDGE — no
    // forked copies).
    assert!(
        msaa_src.contains("g_prep_ctx.mode == PREP_MODE_EDGE"),
        "MSAA+prep PBR opaque must branch the shared shadow read on the EDGE mode"
    );
    assert!(
        msaa_src.contains("textureLoad(prep_uv,") && msaa_src.contains("textureLoad(prep_vcolor,"),
        "MSAA+prep PBR opaque cs_opaque (PRIMARY) must read the prep UV/vcolor arrays"
    );
    // The recompute helpers STAY under MSAA+prep (cs_edge recomputes UV/vcolor —
    // 5b-attrs deferred).
    assert!(
        msaa_src.contains("fn _texture_uv_per_vertex(")
            && msaa_src.contains("fn _vertex_color_per_vertex("),
        "MSAA+prep PBR opaque must KEEP the recompute helpers (cs_edge recomputes attrs; 5b-attrs deferred)"
    );

    // Control 3 (stage 5b-shadow): MSAA OFF still keeps the inline sampler
    // DROPPED (stage 4) and reads only the full-screen buffer (no edges → no
    // compact edge buffer / no EDGE read).
    let no_msaa_src = render(&prep_key, "opaque/pbr prep-on no-msaa");
    assert!(
        !no_msaa_src.contains("textureLoad(prep_edge_shadow"),
        "no-MSAA PBR opaque must NOT read the compact edge buffer (no edges)"
    );

    // Measurement: report the prep (no-MSAA shadow-from-buffer) PBR size and the
    // MSAA module size. The prep-OFF baselines are gone (opaque is prep-only).
    eprintln!(
        "[stage4] PBR opaque no-MSAA — prep-read(shadow_from_buffer): {} B",
        src.len(),
    );
    eprintln!(
        "[stage5b] PBR opaque MSAA4 — prep-on(edge-shadow buffer): {} B",
        msaa_src.len(),
    );
}

/// Render the material-classify shader (bind groups + compute concatenated)
/// for a given config. Mirrors the renderer's `ShaderTemplateMaterialClassify`
/// build path so the gating is exercised exactly as the pipeline cache does.
fn render_classify(msaa: Option<u32>, emit_edge_data: bool, label: &str) -> String {
    render_classify_slots(msaa, emit_edge_data, true, label)
}

fn render_classify_slots(
    msaa: Option<u32>,
    emit_edge_data: bool,
    wide_edge_slots: bool,
    label: &str,
) -> String {
    use crate::render_passes::material_classify::shader::cache_key::ShaderCacheKeyMaterialClassify;
    use crate::render_passes::material_classify::shader::template::ShaderTemplateMaterialClassify;
    ShaderTemplateMaterialClassify::try_from(&ShaderCacheKeyMaterialClassify {
        wide_edge_slots,
        msaa_sample_count: msaa,
        bucket_count: crate::dynamic_materials::first_party_bucket_entries().len() as u32,
        emit_edge_data,
    })
    .unwrap_or_else(|e| panic!("{label}: template build failed: {e:?}"))
    .into_source()
    .unwrap_or_else(|e| panic!("{label}: render failed: {e:?}"))
}

#[test]
fn material_classify_shader_validates() {
    // U0 (`docs/plans/unified-edge-shading.md`): the classify shader must
    // naga-validate per (msaa, emit) config, including the MSAA edge path.
    for (msaa, emit) in [(None, false), (Some(4u32), true)] {
        let label = format!("classify msaa={msaa:?} emit={emit}");
        let src = render_classify(msaa, emit, &label);
        naga_validate(&src, &label);
        assert!(
            src.contains("fn cs_main("),
            "{label}: classify module missing `fn cs_main` entry point"
        );
    }

    // On the MSAA edge path, both edge scaffolds must render: the edge_id_tex
    // storage texture (declared + written) and the ANY-sample tile_mask branch.
    let on = render_classify(Some(4), true, "classify on");
    // Accumulator-clear stride pin: the clear must cover the FULL 32-word
    // (4 slots x 8 words) per-edge region — when the slots widened 16->32
    // bytes for the per-sample SSR descriptor, a stale 16-word clear left
    // the upper half of the edge-id range never-cleared (stale resolves).
    assert!(
        on.contains("edge_id * 32u") && on.contains("ci < 32u"),
        "wide classify accumulator clear must cover 32B x 4 slots = 32 words"
    );
    // Narrow (SSR-off) variant: 16-byte slots -> 16-word clear, and the
    // wide stride must be absent (the allocation is half the size).
    let narrow = render_classify_slots(Some(4), true, false, "classify narrow");
    assert!(
        narrow.contains("edge_id * 16u")
            && narrow.contains("ci < 16u")
            && !narrow.contains("edge_id * 32u"),
        "narrow classify accumulator clear must cover 16B x 4 slots = 16 words"
    );
    assert!(
        on.contains("var edge_id_tex: texture_storage_2d<r32uint, write>"),
        "MSAA classify must declare `edge_id_tex` storage texture (binding 11)"
    );
    assert!(
        on.contains("textureStore(edge_id_tex,"),
        "MSAA classify must write `edge_id_tex`"
    );
    assert!(
        on.contains("ubucket1"),
        "MSAA classify must build the ANY-sample tile_mask (4-sample OR)"
    );
    // Unified-edge U2b-3: the per-bucket + skybox edge-SAMPLE-LIST machinery
    // (`append_edge_sample`) is REMOVED — it fed only the deleted cs_edge /
    // skybox_edge_resolve pipelines. cs_shade drives edge shading from the
    // edge-id texture + the packed slot map, so the slot-map pack (edge_data
    // store of `slot_map` / the 16-bit `slot_base` form) must remain.
    assert!(
        !on.contains("fn append_edge_sample("),
        "U2b-3: append_edge_sample (edge-sample lists) must be REMOVED"
    );
    assert!(
        on.contains("edge_slot_map_base"),
        "cs_shade still needs the slot_map pack — edge_slot_map_base must remain"
    );
}

#[test]
fn material_prep_shader_validates() {
    use crate::render_passes::material_prep::shader::cache_key::ShaderCacheKeyMaterialPrep;
    use crate::render_passes::material_prep::shader::template::ShaderTemplateMaterialPrep;
    for msaa in [None, Some(4u32)] {
        let label = format!("material_prep msaa={msaa:?}");
        let src = ShaderTemplateMaterialPrep::try_from(&ShaderCacheKeyMaterialPrep {
            msaa_sample_count: msaa,
            max_shadow_casters: 4,
            sscs_enabled: false,
            sscs_step_count: 16,
            reverse_z: false,
            velocity: false,
            half_res_shadows: false,
        })
        .unwrap_or_else(|e| panic!("{label}: template build failed: {e:?}"))
        .into_source()
        .unwrap_or_else(|e| panic!("{label}: render failed: {e:?}"));
        naga_validate(&src, &label);
        assert!(
            src.contains("fn cs_prep("),
            "{label}: prep module missing `fn cs_prep` entry point"
        );
        // Stage 5b-shadow: the MSAA prep module ALSO carries `cs_prep_edge`
        // (per-edge-sample shadow → compact edge buffer); the no-MSAA module does
        // NOT (no edges). Both must validate via naga above. The shared
        // shadow-visibility helper is the single source for both kernels.
        assert!(
            src.contains("fn compute_shadow_visibility_packed("),
            "{label}: prep module missing shared `compute_shadow_visibility_packed` helper"
        );
        if msaa.is_some() {
            assert!(
                src.contains("fn cs_prep_edge("),
                "{label}: MSAA prep module missing `fn cs_prep_edge` entry point"
            );
            assert!(
                src.contains("textureStore(edge_shadow_out"),
                "{label}: cs_prep_edge must write the compact edge-shadow texture"
            );
        } else {
            assert!(
                !src.contains("fn cs_prep_edge("),
                "{label}: no-MSAA prep module must NOT emit `cs_prep_edge` (no edges)"
            );
        }
    }
}

#[test]
fn material_prep_half_res_shadow_shaders_validate() {
    // `ShadowMaskResolution::Half`: every permutation of the half variant
    // (MSAA branch, TAA velocity, SSCS, depth convention, one and two packed
    // layers) must validate with all its entry points, and the full variant
    // must carry none of it.
    use crate::render_passes::material_prep::shader::cache_key::ShaderCacheKeyMaterialPrep;
    use crate::render_passes::material_prep::shader::template::ShaderTemplateMaterialPrep;
    let render = |key: &ShaderCacheKeyMaterialPrep, label: &str| {
        ShaderTemplateMaterialPrep::try_from(key)
            .unwrap_or_else(|e| panic!("{label}: template build failed: {e:?}"))
            .into_source()
            .unwrap_or_else(|e| panic!("{label}: render failed: {e:?}"))
    };
    for (msaa, velocity) in [(None, false), (None, true), (Some(4u32), false)] {
        for sscs_enabled in [false, true] {
            for reverse_z in [false, true] {
                for max_shadow_casters in [4u32, 8] {
                    let mut key = ShaderCacheKeyMaterialPrep {
                        msaa_sample_count: msaa,
                        max_shadow_casters,
                        sscs_enabled,
                        sscs_step_count: 16,
                        reverse_z,
                        velocity,
                        half_res_shadows: true,
                    };
                    let label = format!("material_prep half {key:?}");
                    let src = render(&key, &label);
                    naga_validate(&src, &label);
                    assert!(
                        src.contains("fn cs_prep_shadow_half("),
                        "{label}: missing the half-resolution shadow entry point"
                    );
                    assert!(
                        src.contains("let packed = half_res_shadow_visibility(cam, coords, dims,"),
                        "{label}: cs_prep must fill the mask from the half-resolution samples"
                    );
                    // The fallback, the half pass and (MSAA) the edge kernel.
                    let full_res_calls = src
                        .matches(
                            "compute_shadow_visibility_packed(pixel_xy, world_pos, view_z, normal)",
                        )
                        .count();
                    assert_eq!(
                        full_res_calls,
                        if msaa.is_some() { 3 } else { 2 },
                        "{label}: unexpected full-resolution shadow call sites"
                    );
                    assert_eq!(
                        src.contains("fn cs_prep_edge("),
                        msaa.is_some(),
                        "{label}: cs_prep_edge is MSAA-only"
                    );

                    key.half_res_shadows = false;
                    let label = format!("material_prep full {key:?}");
                    let src = render(&key, &label);
                    for name in [
                        "half_res_",
                        "half_shadow_",
                        "half_guide_",
                        "cs_prep_shadow_half",
                        "HALF_",
                    ] {
                        assert!(
                            !src.contains(name),
                            "{label}: the full variant must not contain `{name}`"
                        );
                    }
                }
            }
        }
    }
}

#[test]
fn custom_opaque_shaders_validate() {
    use awsm_renderer_materials::ShaderIncludes as S;
    // empty (leanest), all (Tier-A), and an explicit Tier-B declaration (must
    // still validate — Tier-B is masked off on the Custom path).
    let tier_b = S::BRDF
        .union(S::APPLY_LIGHTING)
        .union(S::MATERIAL_COLOR_CALC);
    for inc in [S::empty(), S::all(), tier_b] {
        for (msaa, mips) in CONFIGS {
            let label = format!(
                "opaque/custom inc={:?} msaa={msaa:?} mips={mips}",
                inc.bits()
            );
            let src = render(&custom_key(inc, msaa, mips), &label);
            naga_validate(&src, &label);
        }
    }
}

#[test]
fn custom_froxel_lights_accessors_validate() {
    // Stage 7: a custom material with LIGHT_ACCESS can iterate the per-pixel
    // froxel-culled lights via material_pixel_light_count / material_pixel_light
    // (which wrap the froxel_walk SSOT). Assert it validates AND that froxel_walk
    // got pulled into the Custom kernel (custom never has APPLY_LIGHTING, so the
    // `light_access && !apply_lighting` include path must supply it).
    use awsm_renderer_materials::ShaderIncludes as S;
    let dyn_id = MaterialShaderId::from_dynamic_raw(MaterialShaderId::DYNAMIC_START);
    let mut bucket_entries = crate::dynamic_materials::first_party_bucket_entries();
    bucket_entries.push(BucketEntry {
        shader_id: dyn_id,
        base: ShadingBase::Custom,
        pbr_features: awsm_renderer_materials::pbr::PbrFeatures::default().bits(),
        name: "froxel_lit".to_string(),
    });
    let fragment = "var c = vec3<f32>(0.0);\n\
        let n = material_pixel_light_count(input);\n\
        for (var i = 0u; i < n; i = i + 1u) {\n\
            let l = material_pixel_light(input, i);\n\
            let s = light_sample(l, input.world_normal, input.world_position);\n\
            c = c + s.radiance * s.n_dot_l;\n\
        }\n\
        return OpaqueShadingOutput(c, 1.0);";
    for (msaa, mips) in CONFIGS {
        let key = ShaderCacheKeyMaterialOpaque {
            write_ssr_descriptor: false,
            reverse_z: false,
            texture_pool_arrays_len: 1,
            texture_pool_samplers_len: 1,
            msaa_sample_count: msaa,
            mipmaps: mips,
            max_shadow_casters: 4,
            sscs_enabled: false,
            sscs_step_count: 16,
            shader_id: dyn_id,
            base: ShadingBase::Custom,
            owns_skybox: false,
            pbr_features: awsm_renderer_materials::pbr::PbrFeatures::default().bits(),
            dispatch_hash: 1,
            dynamic_shader: Some(DynamicShaderInfo {
                wgsl_alpha: None,
                shader_includes: S::LIGHT_ACCESS,
                struct_decl: "struct MaterialData { _pad: u32, };".to_string(),
                loader_decl:
                    "fn material_data_load(byte_offset: u32) -> MaterialData { return MaterialData(0u); }"
                        .to_string(),
                wgsl_fragment: fragment.to_string(),
            }),
            bucket_entries: bucket_entries.clone(),
        };
        let label = format!("opaque/custom-froxel-lit msaa={msaa:?} mips={mips}");
        let src = render(&key, &label);
        naga_validate(&src, &label);
        assert!(
            src.contains("fn froxel_base_for_pixel("),
            "{label}: froxel_walk SSOT not pulled into the custom LIGHT_ACCESS kernel"
        );
        assert!(
            src.contains("if (lights_info.data.x == 0u) {"),
            "{label}: the counts of a cull that no longer runs must not be read"
        );
        assert!(
            src.contains("fn material_pixel_light("),
            "{label}: custom froxel-light accessor missing"
        );
    }
}

#[test]
fn custom_opaque_can_reflect() {
    // `material_reflect` compiles with and without SSR. With it, what the
    // material says is stored in the descriptor the SSR passes read, and it
    // gets back the share of the reflection that the trace leaves over.
    let dyn_id = MaterialShaderId::from_dynamic_raw(MaterialShaderId::DYNAMIC_START);
    let mut bucket_entries = crate::dynamic_materials::first_party_bucket_entries();
    bucket_entries.push(BucketEntry {
        shader_id: dyn_id,
        base: ShadingBase::Custom,
        pbr_features: awsm_renderer_materials::pbr::PbrFeatures::default().bits(),
        name: "wet".to_string(),
    });
    let trace = include_str!("render_passes/ssr/shader/ssr_wgsl/trace.wgsl");
    let constant = |name: &str| {
        let start = trace.find(name).expect(name) + name.len();
        trace[start..].split(';').next().unwrap_or_default().trim()
    };
    let gate = constant("const SSR_SPREAD_GATE: f32 =");
    let cutoff = constant("const SSR_SPREAD_CUTOFF: f32 =");
    for ssr in [true, false] {
        for (msaa, mips) in CONFIGS {
            let key = ShaderCacheKeyMaterialOpaque {
                write_ssr_descriptor: ssr,
                reverse_z: false,
                texture_pool_arrays_len: 1,
                texture_pool_samplers_len: 1,
                msaa_sample_count: msaa,
                mipmaps: mips,
                max_shadow_casters: 4,
                sscs_enabled: false,
                sscs_step_count: 16,
                shader_id: dyn_id,
                base: ShadingBase::Custom,
                owns_skybox: false,
                pbr_features: awsm_renderer_materials::pbr::PbrFeatures::default().bits(),
                dispatch_hash: 1,
                dynamic_shader: Some(DynamicShaderInfo {
                    wgsl_alpha: None,
                    shader_includes: awsm_renderer_materials::ShaderIncludes::empty(),
                    struct_decl: "struct MaterialData { _pad: u32, };".to_string(),
                    loader_decl:
                        "fn material_data_load(byte_offset: u32) -> MaterialData { return MaterialData(0u); }"
                            .to_string(),
                    wgsl_fragment: "let keep = material_reflect(vec3<f32>(0.04), 0.1);\n\
                        return OpaqueShadingOutput(vec3<f32>(keep), 1.0);"
                        .to_string(),
                }),
                bucket_entries: bucket_entries.clone(),
            };
            let label = format!("opaque/custom-reflect ssr={ssr} msaa={msaa:?} mips={mips}");
            let src = render(&key, &label);
            naga_validate(&src, &label);
            // Every arm that shades clears it, calls the material and reads it:
            // the one kernel, or with MSAA the inside and the edge samples.
            let arms = match (ssr, msaa) {
                (false, _) => 0,
                (true, None) => 1,
                (true, Some(_)) => 2,
            };
            for step in [
                "g_material_reflection = vec4<f32>(0.0);",
                "ssr_reflectivity = g_material_reflection.rgb;",
                "ssr_spread = g_material_reflection.a;",
            ] {
                assert_eq!(src.matches(step).count(), arms, "{label}: {step}");
            }
            assert_eq!(
                src.contains("g_material_reflection = vec4<f32>(r, s);"),
                ssr,
                "{label}: material_reflect must store what it is given"
            );
            // The trace adds `reflectivity * (1 - ramp)`; what the material
            // keeps has to be that same ramp, or the environment counts twice.
            assert_eq!(
                src.contains(&format!("return smoothstep({gate}, {cutoff}, s);")),
                ssr,
                "{label}: material_reflect must return the ramp the SSR trace leaves over"
            );
        }
    }
}

pub(crate) fn transparent_first_party_key(
    base: ShadingBase,
    msaa: Option<u32>,
) -> ShaderCacheKeyMaterialTransparent {
    ShaderCacheKeyMaterialTransparent {
        instancing_transforms: false,
        attributes: ShaderMaterialVertexAttributes {
            normals: true,
            tangents: true,
            color_sets: None,
            uv_sets: Some(1),
        },
        texture_pool_arrays_len: 1,
        texture_pool_samplers_len: 1,
        msaa_sample_count: msaa,
        reactive: false,
        hud_post: false,
        weighted: false,
        mipmaps: true,
        reverse_z: false,
        base,
        forward_opaque: false,
        pbr_features: awsm_renderer_materials::pbr::PbrFeatures::default().bits(),
        tangents: true,
        prepass: Default::default(),
        dispatch_hash: 0,
        dynamic_shader_id: None,
        dynamic_shader: None,
        dynamic_vertex_shader: None,
        froxel_slice_count: crate::render_passes::light_culling::buffers::DEFAULT_SLICE_COUNT,
    }
}

/// Without a use for the tangent, it is not interpolated and the normal map not
/// sampled. The depth prepass outputs the position alone, marked invariant in
/// it and in the shader that runs after it.
#[test]
fn forward_shaders_leave_out_what_they_do_not_need() {
    let render = |key: &ShaderCacheKeyMaterialTransparent| {
        let src = ShaderTemplateMaterialTransparent::try_from(key)
            .unwrap()
            .into_source()
            .unwrap();
        naga_validate(&src, "forward");
        src
    };
    let mut key = transparent_first_party_key(ShadingBase::Pbr, None);
    key.forward_opaque = true;
    let with = render(&key);
    assert!(
        with.contains("world_tangent: vec4<f32>,    //")
            && with.contains("material.normal_tex_info")
    );
    assert!(!with.contains("@invariant"));
    key.tangents = false;
    key.prepass = PrepassRole::After;
    let without = render(&key);
    assert!(!without.contains("@location(2) world_tangent"));
    assert!(!without.contains("texture_uv(material.normal_tex_info"));
    assert!(without.contains("@invariant"));

    let depth = render(
        &crate::render_passes::material_transparent::prepass::shader_cache_key(false, 1, 1, true),
    );
    assert!(depth.contains("@invariant") && depth.contains("fn fs_main() {}"));
    // The fragment stage still declares its input, for the helpers; the vertex
    // stage must not output it.
    assert_eq!(depth.matches("@location(0) world_position").count(), 1);
}

#[test]
fn transparent_custom_with_light_access_gets_lights_and_shadows() {
    // The same loop an opaque custom material writes. Without `light_access`
    // neither the helpers nor the shadow sampling are in the module.
    use awsm_renderer_materials::ShaderIncludes as S;
    let lit = "var c = vec3<f32>(0.0);\n\
        for (var i = 0u; i < material_pixel_light_count(input); i = i + 1u) {\n\
            let s = light_sample(material_pixel_light(input, i), input.world_normal, input.world_position);\n\
            c += s.radiance * s.n_dot_l * material_pixel_light_shadow(input, i);\n\
        }\n\
        return TransparentShadingOutput(vec4<f32>(c * 0.5, 0.5));";
    // `material_reflect` does nothing here, but has to compile.
    let plain =
        "return TransparentShadingOutput(vec4<f32>(0.5 * material_reflect(vec3<f32>(0.04), 0.1)));";
    for (includes, fragment, has) in [(S::LIGHT_ACCESS, lit, true), (S::empty(), plain, false)] {
        // Plain, MSAA, under TAA, and the HUD drawn after TAA's resolve.
        for (msaa, reactive, hud_post) in [
            (None, false, false),
            (Some(4), false, false),
            (None, true, false),
            (None, false, true),
        ] {
            let mut key = transparent_first_party_key(ShadingBase::Custom, msaa);
            key.reactive = reactive;
            key.hud_post = hud_post;
            key.dynamic_shader = Some(DynamicShaderInfo {
                wgsl_alpha: None,
                shader_includes: includes,
                struct_decl: "struct MaterialData { _pad: u32, };".to_string(),
                loader_decl:
                    "fn material_data_load(byte_offset: u32) -> MaterialData { return MaterialData(0u); }"
                        .to_string(),
                wgsl_fragment: fragment.to_string(),
            });
            let label =
                format!("transparent/custom-lit={has} msaa={msaa:?} taa={reactive} hud={hud_post}");
            let src = ShaderTemplateMaterialTransparent::try_from(&key)
                .unwrap_or_else(|e| panic!("{label}: template build failed: {e:?}"))
                .into_source()
                .unwrap_or_else(|e| panic!("{label}: render failed: {e:?}"));
            naga_validate(&src, &label);
            // Unit length, as an opaque custom material gets it.
            assert!(src.contains("normalize(world_normal),"), "{label}: normal");
            for name in [
                "fn material_pixel_light_shadow(",
                "fn sample_shadow_directional(",
            ] {
                assert_eq!(src.contains(name), has, "{label}: {name}");
            }
        }
    }
}

/// Transparent modules for the layout check (`wgsl_layout_tests`): the
/// built-in families, plain and instanced, and a custom material with a vertex
/// hook. `(label, wgsl)`.
pub(crate) fn transparent_layout_variants() -> Vec<(String, String)> {
    let mut keys = Vec::new();
    for base in [
        ShadingBase::Pbr,
        ShadingBase::Unlit,
        ShadingBase::Toon,
        ShadingBase::Flipbook,
    ] {
        for instancing in [false, true] {
            let mut key = transparent_first_party_key(base, None);
            key.instancing_transforms = instancing;
            keys.push((format!("transparent {base:?} inst={instancing}"), key));
        }
    }
    for instancing in [false, true] {
        let mut key = transparent_first_party_key(ShadingBase::Pbr, Some(4));
        key.instancing_transforms = instancing;
        key.forward_opaque = true;
        key.tangents = false;
        key.prepass = PrepassRole::After;
        keys.push((format!("forward without tangents inst={instancing}"), key));
        let key = crate::render_passes::material_transparent::prepass::shader_cache_key(
            instancing, 1, 1, true,
        );
        keys.push((format!("forward prepass inst={instancing}"), key));
    }
    let hook = crate::render_passes::geometry::shader::variant_tests::dynamic_vertex();
    let mut key = transparent_first_party_key(ShadingBase::Custom, None);
    key.dispatch_hash = 1;
    key.dynamic_shader_id = Some(MaterialShaderId::from_dynamic_raw(
        MaterialShaderId::DYNAMIC_START,
    ));
    key.dynamic_shader = Some(DynamicShaderInfo {
        wgsl_alpha: None,
        shader_includes: awsm_renderer_materials::ShaderIncludes::all(),
        struct_decl: hook.struct_decl.clone(),
        loader_decl: hook.loader_decl.clone(),
        wgsl_fragment: "return TransparentShadingOutput(vec4<f32>(input.material.amp));"
            .to_string(),
    });
    key.dynamic_vertex_shader = Some(hook);
    keys.push(("transparent hook".to_string(), key));
    keys.into_iter()
        .map(|(label, key)| {
            let src = ShaderTemplateMaterialTransparent::try_from(&key)
                .unwrap()
                .into_source()
                .unwrap();
            (label, src)
        })
        .collect()
}

#[test]
fn first_party_transparent_shaders_validate() {
    for (base, name) in [
        (ShadingBase::Pbr, "pbr"),
        (ShadingBase::Unlit, "unlit"),
        (ShadingBase::Toon, "toon"),
        (ShadingBase::Flipbook, "flipbook"),
    ] {
        for msaa in [None, Some(4)] {
            let label = format!("transparent/{name} msaa={msaa:?}");
            let key = transparent_first_party_key(base, msaa);
            let src = ShaderTemplateMaterialTransparent::try_from(&key)
                .unwrap_or_else(|e| panic!("{label}: template build failed: {e:?}"))
                .into_source()
                .unwrap_or_else(|e| panic!("{label}: render failed: {e:?}"));
            naga_validate(&src, &label);
        }
    }
}

#[test]
fn custom_transparent_shaders_validate() {
    use awsm_renderer_materials::ShaderIncludes as S;
    let dyn_id = MaterialShaderId::from_dynamic_raw(MaterialShaderId::DYNAMIC_START);
    let tier_b = S::BRDF
        .union(S::APPLY_LIGHTING)
        .union(S::MATERIAL_COLOR_CALC);
    for inc in [S::empty(), S::all(), tier_b] {
        for msaa in [None, Some(4)] {
            let mut key = transparent_first_party_key(ShadingBase::Custom, msaa);
            key.dispatch_hash = 1;
            key.dynamic_shader_id = Some(dyn_id);
            key.dynamic_shader = Some(DynamicShaderInfo {
                wgsl_alpha: None,
                shader_includes: inc,
                struct_decl: "struct MaterialData { _pad: u32, };".to_string(),
                loader_decl:
                    "fn material_data_load(byte_offset: u32) -> MaterialData { return MaterialData(0u); }"
                        .to_string(),
                wgsl_fragment:
                    "return TransparentShadingOutput(vec4<f32>(input.world_normal * 0.5 + 0.5, 0.5));"
                        .to_string(),
            });
            let label = format!("transparent/custom inc={:?} msaa={msaa:?}", inc.bits());
            let src = ShaderTemplateMaterialTransparent::try_from(&key)
                .unwrap_or_else(|e| panic!("{label}: template build failed: {e:?}"))
                .into_source()
                .unwrap_or_else(|e| panic!("{label}: render failed: {e:?}"));
            naga_validate(&src, &label);
        }
    }
}

/// The meshes of weighted blended transparency, for every shading family, with
/// MSAA and with the reactive mask, and the composite. The interface has to fit
/// the pipeline's targets: colour, weight, then the mask.
#[test]
fn weighted_blend_shaders_validate() {
    let dyn_id = MaterialShaderId::from_dynamic_raw(MaterialShaderId::DYNAMIC_START);
    for base in [
        ShadingBase::Pbr,
        ShadingBase::Unlit,
        ShadingBase::Toon,
        ShadingBase::Flipbook,
        ShadingBase::Custom,
    ] {
        for (msaa, reactive) in [(None, false), (Some(4), false), (None, true)] {
            let mut key = transparent_first_party_key(base, msaa);
            key.reactive = reactive;
            if base == ShadingBase::Custom {
                key.dynamic_shader_id = Some(dyn_id);
                key.dynamic_shader = Some(DynamicShaderInfo {
                    wgsl_alpha: None,
                    shader_includes: awsm_renderer_materials::ShaderIncludes::empty(),
                    struct_decl: "struct MaterialData { _pad: u32, };".to_string(),
                    loader_decl: "fn material_data_load(byte_offset: u32) -> MaterialData { return MaterialData(0u); }".to_string(),
                    wgsl_fragment: "return TransparentShadingOutput(vec4<f32>(0.5));".to_string(),
                });
            }
            for weighted in [false, true] {
                key.weighted = weighted;
                let label = format!(
                    "transparent {base:?} msaa={msaa:?} reactive={reactive} weighted={weighted}"
                );
                let src = ShaderTemplateMaterialTransparent::try_from(&key)
                    .unwrap()
                    .into_source()
                    .unwrap();
                naga_validate(&src, &label);
                assert_eq!(
                    src.contains("@location(1) light: vec4<f32>"),
                    weighted,
                    "{label}"
                );
                // One per fragment exit: a custom material returns early.
                let exits = if base == ShadingBase::Custom { 2 } else { 1 };
                assert_eq!(
                    src.matches("out = weighted_output(").count(),
                    if weighted { exits } else { 0 },
                    "{label}"
                );
                assert_eq!(
                    src.matches("out.color = ").count(),
                    if weighted { 1 } else { exits },
                    "{label}: nothing writes the plain colour"
                );
                let mask = if weighted { 2 } else { 1 };
                assert_eq!(
                    src.contains(&format!("@location({mask}) reactive: f32")),
                    reactive,
                    "{label}"
                );
            }
        }
    }

    use crate::render_passes::weighted_blend::shader::{
        cache_key::ShaderCacheKeyWeightedBlend, template::ShaderTemplateWeightedBlend,
    };
    for multisampled in [false, true] {
        let src =
            ShaderTemplateWeightedBlend::try_from(&ShaderCacheKeyWeightedBlend { multisampled })
                .unwrap()
                .into_source()
                .unwrap();
        naga_validate(
            &src,
            &format!("weighted blend composite multisampled={multisampled}"),
        );
    }
}

#[test]
fn taa_reactive_transparent_and_line_shaders_validate() {
    // TAA's transparent variant (reactive mask at @location(1)) for every
    // shading family + a custom material, single-sampled (TAA excludes MSAA).
    let dyn_id = MaterialShaderId::from_dynamic_raw(MaterialShaderId::DYNAMIC_START);
    for (base, name) in [
        (ShadingBase::Pbr, "pbr"),
        (ShadingBase::Unlit, "unlit"),
        (ShadingBase::Toon, "toon"),
        (ShadingBase::Flipbook, "flipbook"),
        (ShadingBase::Custom, "custom"),
    ] {
        for reactive in [false, true] {
            let mut key = transparent_first_party_key(base, None);
            key.reactive = reactive;
            if base == ShadingBase::Custom {
                key.dispatch_hash = 1;
                key.dynamic_shader_id = Some(dyn_id);
                key.dynamic_shader = Some(DynamicShaderInfo {
                    wgsl_alpha: None,
                    shader_includes: awsm_renderer_materials::ShaderIncludes::all(),
                    struct_decl: "struct MaterialData { _pad: u32, };".to_string(),
                    loader_decl: "fn material_data_load(byte_offset: u32) -> MaterialData { return MaterialData(0u); }".to_string(),
                    wgsl_fragment: "return TransparentShadingOutput(vec4<f32>(input.world_normal * 0.5 + 0.5, 0.5));".to_string(),
                });
            }
            let label = format!("transparent/{name} reactive={reactive}");
            let src = ShaderTemplateMaterialTransparent::try_from(&key)
                .unwrap()
                .into_source()
                .unwrap();
            naga_validate(&src, &label);
            let writes = src.matches("out.reactive =").count();
            if reactive {
                assert!(
                    src.contains("@location(1) reactive: f32") && writes >= 1,
                    "{label}: must declare and write the reactive mask"
                );
                // One write per fragment exit: the custom-material early
                // return, and the shared tail.
                let exits = if base == ShadingBase::Custom { 2 } else { 1 };
                assert_eq!(
                    writes, exits,
                    "{label}: one reactive write per fragment exit"
                );
            } else {
                assert!(
                    !src.contains("@location(1) reactive")
                        && !src.contains("out.reactive")
                        && !src.contains("dof_params.z"),
                    "{label}: TAA-off shader must not touch the reactive mask"
                );
            }
        }
    }
    // TAA HUD after the resolve: the unjittered projection, no reactive mask.
    for (base, name) in [(ShadingBase::Pbr, "pbr"), (ShadingBase::Unlit, "unlit")] {
        for hud_post in [false, true] {
            let mut key = transparent_first_party_key(base, None);
            key.hud_post = hud_post;
            let label = format!("transparent/{name} hud_post={hud_post}");
            let src = ShaderTemplateMaterialTransparent::try_from(&key)
                .unwrap()
                .into_source()
                .unwrap();
            naga_validate(&src, &label);
            assert_eq!(
                src.contains("camera.view_proj = camera.view_proj_unjittered;"),
                hud_post,
                "{label}"
            );
        }
    }
    use crate::render_passes::lines::{shader::template::ShaderTemplateLine, ShaderCacheKeyLine};
    for reactive in [false, true] {
        let src = ShaderTemplateLine::try_from(&ShaderCacheKeyLine { reactive })
            .unwrap()
            .into_source()
            .unwrap();
        naga_validate(&src, &format!("line reactive={reactive}"));
        assert_eq!(src.contains("@location(1) reactive: f32"), reactive);
        assert_eq!(src.contains("k_transparent"), reactive);
    }
}

/// The line shader keeps its own mirror of `CameraRaw` (its view and
/// projection). Pin that its `_padding_end` still sits where the shared
/// struct's `dof_params` does, so the mirror stays a prefix of the real
/// layout. TAA's line weight comes from the line uniform (`k_reactive`,
/// `TaaTuning::reactive_lines`), not from the camera.
#[test]
fn line_shader_camera_mirror_reads_dof_params() {
    use crate::render_passes::lines::{shader::template::ShaderTemplateLine, ShaderCacheKeyLine};
    fn member_offset(module: &naga::Module, ty_name: &str, member: &str) -> u32 {
        let (_, ty) = module
            .types
            .iter()
            .find(|(_, t)| t.name.as_deref() == Some(ty_name))
            .unwrap_or_else(|| panic!("no struct {ty_name}"));
        match &ty.inner {
            naga::TypeInner::Struct { members, .. } => {
                members
                    .iter()
                    .find(|m| m.name.as_deref() == Some(member))
                    .unwrap_or_else(|| panic!("{ty_name} has no {member}"))
                    .offset
            }
            other => panic!("{ty_name} is not a struct: {other:?}"),
        }
    }
    let shared_src = include_str!("render_passes/shared/shared_wgsl/camera.wgsl");
    let shared = naga::front::wgsl::parse_str(shared_src).expect("camera.wgsl parses");
    let line_src = ShaderTemplateLine::try_from(&ShaderCacheKeyLine { reactive: true })
        .unwrap()
        .into_source()
        .unwrap();
    let line = naga::front::wgsl::parse_str(&line_src).expect("line shader parses");
    assert!(line_src.contains("out.k_transparent = line_uniform.k_reactive;"));
    assert!(!line_src.contains("_padding_end[1].z"));
    // `_padding_end: array<vec4<f32>, 2>`: element 1 is 16 bytes in.
    assert_eq!(
        member_offset(&line, "CameraRaw", "_padding_end") + 16,
        member_offset(&shared, "CameraRaw", "dof_params"),
        "the line shader's `_padding_end[1]` must be `CameraRaw.dof_params`"
    );
}

#[test]
fn taa_reactive_seed_validates_and_reads_the_right_meta_words() {
    use crate::render_passes::taa::shader::{
        cache_key::ShaderCacheKeyTaaReactiveSeed, template::ShaderTemplateTaaReactiveSeed,
    };
    let ssr_src =
        ShaderTemplateTaaReactiveSeed::try_from(&ShaderCacheKeyTaaReactiveSeed { ssr: true })
            .unwrap()
            .into_source()
            .unwrap();
    naga_validate(&ssr_src, "taa reactive seed (ssr)");
    assert!(ssr_src.contains("reflection_descriptor_tex"));
    let src = ShaderTemplateTaaReactiveSeed::try_from(&ShaderCacheKeyTaaReactiveSeed::default())
        .unwrap()
        .into_source()
        .unwrap();
    naga_validate(&src, "taa reactive seed");
    assert!(
        !src.contains("reflection_descriptor_tex"),
        "the plain seed must not bind the SSR descriptor"
    );
    // The seed reads the material meta as raw words; pin the indices to the
    // shared struct's field order (`is_hud` = 16, the packer's temporal flag
    // in the slot the struct calls `_reserved2` = 22).
    let meta = include_str!("render_passes/shared/shared_wgsl/material_mesh_meta.wgsl");
    let body = meta
        .split("struct MaterialMeshMeta {")
        .nth(1)
        .and_then(|rest| rest.split('}').next())
        .expect("MaterialMeshMeta struct");
    let fields: Vec<&str> = body
        .lines()
        .map(str::trim)
        .filter(|l| !l.starts_with("//") && l.contains(':'))
        .map(|l| l.split(':').next().unwrap().trim())
        .collect();
    let index = |name: &str| fields.iter().position(|f| *f == name).unwrap();
    assert_eq!(index("is_hud"), 16);
    assert_eq!(index("_reserved2"), 22);
    assert!(src.contains("const META_IS_HUD: u32 = 16u;"));
    assert!(src.contains("const META_TEMPORAL_REACTIVE: u32 = 22u;"));
    assert!(
        !src.contains("switch"),
        "Apple GPU rule: no switch in the seed"
    );
    // New objects (`reactive_new_objects`): bit 2 of the same word, the
    // weight from instance bits 17-26 (`seed_instance`), and the bit is the
    // one the meta patch sets.
    assert!(src.contains("const NEW_OBJECT_BIT: u32 = 4u;"));
    assert!(src.contains("let k_new = f32((input.hud_mode >> 17u) & 1023u) / 1023.0;"));
    assert_eq!(
        crate::meshes::meta::new_objects::TAA_FLAG_NEW_OBJECT,
        4,
        "the seed's NEW_OBJECT_BIT"
    );
    assert_eq!(
        crate::meshes::meta::material_meta::MATERIAL_MESH_META_TAA_FLAGS_OFFSET,
        22 * 4
    );
}

#[test]
fn material_final_blend_shader_validates() {
    // The MSAA final_blend compositor must naga-validate for both values of
    // the write_ssr_descriptor axis — ON additionally resolves the per-pixel
    // SSR reflection descriptor from the edge arms' per-sample sums
    // (comment-pinned in final_blend.wgsl / compute.wgsl: a single-sample
    // descriptor makes the SSR composite add all-or-nothing reflection along
    // silhouettes, visibly undoing MSAA).
    use crate::render_passes::material_opaque::shader::edge_cache_key::ShaderCacheKeyMaterialFinalBlend;
    use crate::render_passes::material_opaque::shader::edge_template::ShaderTemplateMaterialFinalBlend;
    for write_ssr_descriptor in [false, true] {
        let key = ShaderCacheKeyMaterialFinalBlend {
            bucket_entries: crate::dynamic_materials::first_party_bucket_entries(),
            color_format: "rgba16float".to_string(),
            write_ssr_descriptor,
        };
        let label = format!("final_blend ssr={write_ssr_descriptor}");
        let src = ShaderTemplateMaterialFinalBlend::try_from(&key)
            .unwrap_or_else(|e| panic!("{label}: template build failed: {e:?}"))
            .into_source()
            .unwrap_or_else(|e| panic!("{label}: render failed: {e:?}"));
        naga_validate(&src, &label);
        // Slot stride tracks the axis (see accumulator_slot_bytes): 8 words
        // (32 B, color + SSR descriptor) when SSR is on, 4 words (16 B,
        // color only — the descriptor half is not allocated) when off.
        let stride = if write_ssr_descriptor { "8u" } else { "4u" };
        assert!(
            src.contains(&format!("(edge_pixel_id * 4u + slot) * {stride}")),
            "{label}: final_blend must read the {stride}-word accumulator stride"
        );
        if write_ssr_descriptor {
            assert!(
                src.contains("let desc_rgb = desc_rgb_sum / 4.0;")
                    && src.contains("textureStore(reflection_descriptor_tex, coords,"),
                "{label}: SSR final_blend must resolve + store the per-pixel \
                 reflection descriptor"
            );
        } else {
            assert!(
                !src.contains("reflection_descriptor_tex"),
                "{label}: SSR-off final_blend must not reference the descriptor"
            );
        }
    }
}

#[test]
fn env_rotation_applied_in_every_env_sampling_path() {
    // env-rotation: `EnvironmentConfig::rotation` turns each environment
    // cubemap INDEPENDENTLY (skybox / specular / irradiance). Two things have
    // to hold, and this pins both:
    //
    //  1. EVERY consumer of an env cubemap rotates its lookup direction —
    //     miss one and that path silently ignores the author's rotation.
    //  2. Each consumer uses ITS OWN SLOT's matrix. This is the subtle half:
    //     with a single shared matrix any wiring "worked", but now that the
    //     slots can disagree, a consumer reading the wrong one is a real bug
    //     that only shows when an author points two slots different ways.
    //     Note especially that SSR's `skybox_tex` binding is actually the
    //     PREFILTERED ENV (see ssr/bind_group.rs), so SSR takes SPECULAR.
    //
    // The matrices upload already-inverted and are identity when unrotated, so
    // these are RUNTIME values, not template axes: asserting the rotate exists
    // in every permutation also catches a `{% if env_rotation %}` gate
    // sneaking in later.
    const SKYBOX_CALL: &str = "env_rot * ray_dir";
    const IBL_SPECULAR_CALL: &str = "ibl_info.spec_rot * R";
    const IBL_DIFFUSE_ARG: &str = "ibl_info.irr_rot";
    const SSR_CALL: &str = "env_rot * dir_w";

    // 1) Opaque PBR: specular (samplePrefilteredEnv) + diffuse
    //    (sampleIrradiance) both rotate.
    for (msaa, mips) in CONFIGS {
        let key = first_party_key(MaterialShaderId::PBR, ShadingBase::Pbr, false, msaa, mips);
        let label = format!("opaque/pbr env-rotation msaa={msaa:?} mips={mips}");
        let src = render(&key, &label);
        naga_validate(&src, &label);
        assert!(
            src.contains(IBL_SPECULAR_CALL),
            "{label}: specular IBL must rotate its lookup: `{IBL_SPECULAR_CALL}`"
        );
        assert!(
            src.contains(IBL_DIFFUSE_ARG),
            "{label}: diffuse IBL must rotate by the IRRADIANCE slot: `{IBL_DIFFUSE_ARG}`"
        );
        // ...and must NOT cross the two. Sampling the irradiance cubemap with
        // the specular matrix (or vice versa) is invisible while the slots
        // hold equal rotations and wrong the moment they don't — exactly the
        // bug the per-slot split introduces, so pin it explicitly.
        assert!(
            !src.contains("irradiance_sampler, ibl_info.spec_rot"),
            "{label}: irradiance must not be sampled with the SPECULAR rotation"
        );
        assert!(
            !src.contains("ibl_info.irr_rot * R"),
            "{label}: prefiltered env must not be sampled with the IRRADIANCE rotation"
        );
    }

    // 2) The skybox writer. It compiles with `inc = skybox_only`, so it CANNOT
    //    reach `get_lights_info()` — it must read the always-bound
    //    `lights_info` uniform through `env_rotation_mat`. Pin both halves:
    //    the rotate itself, and the fact the matrix comes from that uniform.
    {
        for (msaa, mips) in CONFIGS {
            let mut key =
                first_party_key(MaterialShaderId::PBR, ShadingBase::Pbr, false, msaa, mips);
            key.owns_skybox = true;
            let label = format!("skybox env-rotation msaa={msaa:?} mips={mips}");
            let src = render(&key, &label);
            naga_validate(&src, &label);
            assert!(
                src.contains(SKYBOX_CALL),
                "{label}: skybox must rotate its view ray: `{SKYBOX_CALL}`"
            );
            assert!(
                src.contains("env_rotation_mat(lights_info)"),
                "{label}: the skybox kernel has no light accessors — it must read the \
                 rotation via `env_rotation_mat(lights_info)`"
            );
        }
    }

    // 3) The SSR miss fallback, which mirrors the matrix through SsrParams.
    {
        use crate::render_passes::ssr::shader::cache_key::{
            ShaderCacheKeySsr, ShaderCacheKeySsrTrace, SsrMode, SsrTrace,
        };
        use crate::render_passes::ssr::shader::template::ShaderTemplateSsr;
        for mode in [SsrMode::Mirror, SsrMode::Glossy] {
            for trace in [SsrTrace::LinearDda, SsrTrace::HiZ] {
                let key = ShaderCacheKeySsr::Trace(ShaderCacheKeySsrTrace {
                    mode,
                    trace,
                    half_res: false,
                    multisampled_geometry: false,
                    reverse_z: false,
                    debug: 0,
                    bvh: false,
                });
                let label = format!("ssr env-rotation mode={mode:?} trace={trace:?}");
                let src = ShaderTemplateSsr::try_from(&key)
                    .unwrap_or_else(|e| panic!("{label}: template build failed: {e:?}"))
                    .into_source()
                    .unwrap_or_else(|e| panic!("{label}: render failed: {e:?}"));
                naga_validate(&src, &label);
                assert!(
                    src.contains(SSR_CALL),
                    "{label}: the SSR env fallback must rotate its lookup: `{SSR_CALL}`"
                );
            }
        }
    }
}

#[test]
fn box_projected_probe_in_both_env_paths() {
    // box-projected-probe (comment-pinned in brdf_pbr.wgsl + trace.wgsl): the
    // reflection-probe parallax correction must go through the ONE shared
    // `box_project_env_dir` helper (shared_wgsl/math.wgsl) in BOTH specular
    // env consumers — the material IBL path and the SSR miss fallback — with
    // the SAME (dir, world_pos, center_enabled, half_extents) argument shape,
    // or the two paths drift and a probe-anchored reflection jumps when a
    // pixel crosses from SSR-hit to fallback. The gate is the RUNTIME
    // `center_enabled.w` (probe off = zeroed uniform = classic direction-only
    // sampling), NOT a template axis — pin that no `{% if probe %}`-style
    // axis snuck in by asserting the call exists in every permutation.
    const IBL_CALL: &str =
        "box_project_env_dir(R, world_position, ibl_info.probe_center_enabled, ibl_info.probe_half)";
    const SSR_CALL: &str = "box_project_env_dir(dir_raw, world_pos, \
         params.probe_center_enabled, params.probe_half_pad.xyz)";
    for (msaa, mips) in CONFIGS {
        for write_ssr_descriptor in [false, true] {
            let mut key =
                first_party_key(MaterialShaderId::PBR, ShadingBase::Pbr, false, msaa, mips);
            key.write_ssr_descriptor = write_ssr_descriptor;
            let label =
                format!("opaque/pbr probe msaa={msaa:?} mips={mips} ssr={write_ssr_descriptor}");
            let src = render(&key, &label);
            naga_validate(&src, &label);
            assert!(
                src.contains(IBL_CALL),
                "{label}: IBL specular must box-project through the shared helper `{IBL_CALL}`"
            );
        }
    }
    {
        use crate::render_passes::ssr::shader::cache_key::{
            ShaderCacheKeySsr, ShaderCacheKeySsrTrace, SsrMode, SsrTrace,
        };
        use crate::render_passes::ssr::shader::template::ShaderTemplateSsr;
        for mode in [SsrMode::Mirror, SsrMode::Glossy] {
            for trace in [SsrTrace::LinearDda, SsrTrace::HiZ] {
                let key = ShaderCacheKeySsr::Trace(ShaderCacheKeySsrTrace {
                    mode,
                    trace,
                    half_res: false,
                    multisampled_geometry: false,
                    reverse_z: false,
                    debug: 0,
                    bvh: false,
                });
                let label = format!("ssr probe mode={mode:?} trace={trace:?}");
                let src = ShaderTemplateSsr::try_from(&key)
                    .unwrap_or_else(|e| panic!("{label}: template build failed: {e:?}"))
                    .into_source()
                    .unwrap_or_else(|e| panic!("{label}: render failed: {e:?}"));
                naga_validate(&src, &label);
                assert!(
                    src.contains(SSR_CALL),
                    "{label}: SSR env fallback must box-project through the shared helper \
                     `{SSR_CALL}`"
                );
            }
        }
    }
}

#[test]
fn ssr_bvh_shaders_validate() {
    // Software-BVH reflections (design in the bvh.rs module docs): the bvh_trace
    // module must naga-validate for every axis combo, carry the world-space
    // traversal essentials (bounded stack walk + no-cull Möller–Trumbore +
    // the near-mirror eligibility gate), and constrained hit shading only
    // (no recursion: exactly one traversal loop, emissive + env term).
    // The screen-space trace's bvh axis must consume the hit target in its
    // miss fallback when ON and reference none of it when OFF (zero-cost).
    use crate::render_passes::ssr::shader::cache_key::{
        ShaderCacheKeySsr, ShaderCacheKeySsrBvhTrace, ShaderCacheKeySsrTrace, SsrMode, SsrTrace,
    };
    use crate::render_passes::ssr::shader::template::ShaderTemplateSsr;
    for multisampled_geometry in [false, true] {
        for reverse_z in [false, true] {
            let key = ShaderCacheKeySsr::BvhTrace(ShaderCacheKeySsrBvhTrace {
                multisampled_geometry,
                reverse_z,
            });
            let label = format!("ssr bvh msaa={multisampled_geometry} reverse_z={reverse_z}");
            let src = ShaderTemplateSsr::try_from(&key)
                .unwrap_or_else(|e| panic!("{label}: template build failed: {e:?}"))
                .into_source()
                .unwrap_or_else(|e| panic!("{label}: render failed: {e:?}"));
            naga_validate(&src, &label);
            assert!(
                src.contains("spread > BVH_SPREAD_MAX"),
                "{label}: must gate on the near-mirror spread bound"
            );
            assert!(
                src.contains("var stack: array<u32, 28>"),
                "{label}: bounded traversal stack"
            );
            assert!(
                src.contains("fn tri_hit("),
                "{label}: Möller–Trumbore intersector"
            );
            assert!(
                src.contains("inst.emissive.rgb + env_c"),
                "{label}: constrained hit shading (emissive + env term only)"
            );
            // Grazing gate: noisy far-pixel normals tilt mirror rays below
            // the reflector's tangent plane; tracing those paints a false
            // dark self-hit band across the horizon (mirror-scene A/B).
            assert!(
                src.contains("if (up < 0.005) {"),
                "{label}: grazing rays must fall through to the env fallback"
            );
        }
    }
    // Trace consumption: ON pins the select over the env fallback; OFF must
    // compile no bvh reference at all.
    for bvh in [false, true] {
        let key = ShaderCacheKeySsr::Trace(ShaderCacheKeySsrTrace {
            mode: SsrMode::Glossy,
            trace: SsrTrace::LinearDda,
            half_res: false,
            multisampled_geometry: false,
            reverse_z: false,
            debug: 0,
            bvh,
        });
        let label = format!("ssr trace bvh={bvh}");
        let src = ShaderTemplateSsr::try_from(&key)
            .unwrap_or_else(|e| panic!("{label}: template build failed: {e:?}"))
            .into_source()
            .unwrap_or_else(|e| panic!("{label}: render failed: {e:?}"));
        naga_validate(&src, &label);
        if bvh {
            assert!(
                src.contains("select(env, bvh_color, bvh_sample.a > 0.5 && march_steps > 0)"),
                "{label}: miss fallback must prefer a real BVH hit over the env"
            );
        } else {
            assert!(
                !src.contains("bvh_tex"),
                "{label}: bvh-off trace must reference no bvh binding"
            );
        }
    }
}

#[test]
fn ssr_shaders_validate() {
    // SSR trace shader must naga-validate for EVERY permutation
    // (mode × trace-strategy × half_res × msaa × reverse_z) — proving the §5a
    // zero-cost templating emits valid WGSL for each variant, and that the
    // shared `camera.wgsl` / `math.wgsl` includes resolve. Also asserts the
    // compute entry point exists (the dispatch selects it by name).
    // `SsrTrace::HiZ` additionally must reference the pyramid binding.
    // Temporal is NOT a trace axis anymore: history accumulation moved to the
    // dedicated temporal pass (see `ssr_temporal_shader_validates`), so the
    // trace must carry NO history bindings in any variant.
    use crate::render_passes::ssr::shader::cache_key::{
        ShaderCacheKeySsr, ShaderCacheKeySsrTrace, SsrMode, SsrTrace,
    };
    use crate::render_passes::ssr::shader::template::ShaderTemplateSsr;
    for mode in [SsrMode::Mirror, SsrMode::Glossy] {
        for trace in [SsrTrace::LinearDda, SsrTrace::HiZ] {
            for reverse_z in [false, true] {
                for half_res in [false, true] {
                    for multisampled_geometry in [false, true] {
                        let key = ShaderCacheKeySsr::Trace(ShaderCacheKeySsrTrace {
                            mode,
                            trace,
                            half_res,
                            multisampled_geometry,
                            reverse_z,
                            debug: 0,
                            bvh: false,
                        });
                        let label = format!(
                            "ssr mode={mode:?} trace={trace:?} \
                         half_res={half_res} msaa={multisampled_geometry} reverse_z={reverse_z}"
                        );
                        let src = ShaderTemplateSsr::try_from(&key)
                            .unwrap_or_else(|e| panic!("{label}: template build failed: {e:?}"))
                            .into_source()
                            .unwrap_or_else(|e| panic!("{label}: render failed: {e:?}"));
                        naga_validate(&src, &label);
                        assert!(
                            src.contains("fn cs_main("),
                            "{label}: SSR module missing `fn cs_main` entry point"
                        );
                        // Temporal accumulation lives in the dedicated pass:
                        // the trace must never reference history.
                        assert!(
                            !src.contains("history_prev"),
                            "{label}: trace must not reference history_prev \
                             (temporal accumulation moved to temporal.wgsl)"
                        );
                        // Deterministic mirror (comment-pinned in trace.wgsl):
                        // mirror pixels take the FIXED 0.5 march phase — no
                        // per-pixel IGN, no per-frame dither. Bilinear scene
                        // depth makes the intersection continuous, so a
                        // perfect mirror needs no stochastic supersampling.
                        assert!(
                            src.contains("select(glossy_jitter, 0.5, spread < MIRROR_SPREAD_EPS)"),
                            "{label}: trace must select the deterministic 0.5 \
                             phase for mirror pixels (spread < MIRROR_SPREAD_EPS)"
                        );
                        // Bilinear scene depth (comment-pinned in trace.wgsl):
                        // THE fundamental fix for the quantization family —
                        // hit tests interpolate the 2x2 raw-depth neighborhood
                        // (sky-guarded) so intersections are continuous.
                        assert!(
                            src.contains(
                                "fn scene_depth_at(pix: vec2<f32>, fdims: vec2<f32>) -> f32 {"
                            ) && src.contains(
                                "return mix(mix(d00, d10, f.x), mix(d01, d11, f.x), f.y);"
                            ),
                            "{label}: trace must sample scene depth bilinearly \
                             (sky-guarded scene_depth_at) in its hit tests"
                        );
                        // Glossy depth-phase (comment-pinned): in the Hi-Z
                        // path the per-pixel IGN jitter can only act through
                        // the in-cell evaluation phase (crossings are
                        // geometric); mirror pixels evaluate mid-cell (0.5),
                        // deterministically.
                        if trace == SsrTrace::HiZ {
                            assert!(
                                src.contains(
                                    "let s_eval = mix(s_cur, min(s_next, screen_len), eval_phase);"
                                ) && src.contains(
                                    "let eval_phase = select(glossy_jitter, 0.5, spread < MIRROR_SPREAD_EPS);"
                                ),
                                "{label}: Hi-Z trace must phase its ray-depth \
                                 evaluation point within the cell (glossy IGN; \
                                 mirror mid-cell deterministic)"
                            );
                        }
                        // Bilinear hit-color reconstruction for the mirror
                        // mode (comment-pinned in trace.wgsl): nearest
                        // sampling dots thin magnified source features.
                        assert!(
                            src.contains("hit_color = mix(mix(h00, h10, hfrac.x), mix(h01, h11, hfrac.x), hfrac.y);"),
                            "{label}: the sharp hit path must reconstruct the \
                             hit color bilinearly at the refined sub-texel \
                             hit_uv (both mode templates carry it — the live \
                             pipeline always compiles Glossy, mirror is its \
                             runtime spread~0 branch)"
                        );
                        // Travel-scaled glossy cone (comment-pinned in
                        // trace.wgsl): rough-reflection blur must grow with
                        // travel like a cone footprint — contact reflections
                        // sharpen like contact shadows.
                        if mode == SsrMode::Glossy {
                            assert!(
                                src.contains("let cone = clamp(screen_travel / (0.12 * f32(full_dims.y)), 0.3, 1.0);")
                                    && src.contains("* cone;"),
                                "{label}: glossy trace must scale its disk-blur \
                                 radius with screen-space travel (cone growth)"
                            );
                        }
                        // SSR->IBL crossfade (comment-pinned in trace.wgsl):
                        // output scales by the inverse of brdf_pbr's
                        // ssr_ibl_keep ramp — no double-counted reflection
                        // energy in the mid-gloss band.
                        assert!(
                            src.contains(
                                "let ssr_own = 1.0 - smoothstep(SSR_SPREAD_GATE, SSR_SPREAD_CUTOFF, spread);"
                            ) && src.contains("vec4<f32>(reflection * ssr_own, coverage)"),
                            "{label}: trace must crossfade its output against \
                             the IBL specular ramp (ssr-spread-cutoff)"
                        );
                        // Glossy HDR clamp (comment-pinned in trace.wgsl):
                        // bloom-hot reflections keep view-dependent banding
                        // through any blur width — clamp luminance before
                        // filtering (glossy template only; mirror exact).
                        if mode == SsrMode::Glossy {
                            assert!(
                                src.contains(
                                    "hit_color = hit_color * min(1.0, 3.0 / max(hit_lum, 1e-4));"
                                ),
                                "{label}: glossy trace must clamp hit luminance \
                                 before filtering"
                            );
                        }
                        // Mirror-on-mirror fallback (comment-pinned in
                        // trace.wgsl): a hit on a reflective surface samples
                        // a pre-composite color missing its own reflection —
                        // substitute the environment in proportion to the
                        // hit surface's reflectivity (descriptor at the hit).
                        assert!(
                            src.contains("let hit_missing = hit_reflectivity")
                                && src.contains(
                                    "* (1.0 - smoothstep(0.0, SSR_SPREAD_GATE, hit_desc.a));"
                                )
                                && src.contains("hit_color = mix(hit_color, env, hit_missing);"),
                            "{label}: trace must env-substitute hits on \
                             reflective surfaces ONLY where the pre-composite \
                             lacks energy (near-mirror spreads under the \
                             ssr-spread-gate ramp) — reflectivity-only \
                             substitution erases rough metals' reflections"
                        );
                        // Contact-first probe (comment-pinned): the march's
                        // first sample sits at ~1 px, never mid-stride, so
                        // contact geometry cannot be skipped.
                        assert!(
                            src.contains("var s_cur = 1.0;"),
                            "{label}: trace march must start its first probe at ~1 px"
                        );
                        // CROSSING acceptance + post-refine validation
                        // (comment-pinned): a hit is a SIGN CHANGE of
                        // (ray_z - scene_z) across the step (in FRONT at the
                        // previous sample, BEHIND now); the binary refine
                        // converges to the root and the refined penetration
                        // is validated against ONE absolute leak threshold —
                        // angle-robust by construction (the old clause pair
                        // dissolved curved reflections into stipple at steep
                        // cameras).
                        assert!(
                            src.contains("front_prev = ray_z_prev < pscene_z * (1.0 + 1e-4);"),
                            "{label}: trace must detect crossings by the \
                             front-at-previous-sample sign test"
                        );
                        assert!(
                            src.contains("let pen_r = rray_z - rscene_z;")
                                && src.contains("let max_pen = params.thickness + 1e-3 * rscene_z;")
                                && src.contains("hit_conf = 1.0 - smoothstep(0.5, 1.0, max(pen_r, 0.0) / max_pen);"),
                            "{label}: trace must validate the REFINED penetration \
                             against the leak threshold and derive confidence from it"
                        );
                        // The old absolute front bias (+0.01) killed exact
                        // contacts; only the tiny RELATIVE epsilon remains.
                        assert!(
                            !src.contains("scene_z + 0.01") && src.contains("1e-4 * scene_z"),
                            "{label}: trace must use the relative self-intersection \
                             epsilon, not the absolute +0.01 contact-killing bias"
                        );
                        // 8-iteration binary refine (the refined texel is
                        // what hit_uv — and thus the color fetch — uses).
                        assert!(
                            src.contains("for (var b = 0; b < 8; b = b + 1)"),
                            "{label}: trace binary refine must run 8 iterations"
                        );
                        // ENVIRONMENT FALLBACK (comment-pinned in trace.wgsl):
                        // every variant binds the skybox cubemap + sampler and
                        // samples it on a MISS along the world reflected
                        // direction — off-screen reflections return the
                        // environment, never black.
                        assert!(
                            src.contains("var skybox_tex: texture_cube<f32>")
                                && src.contains("var skybox_sampler: sampler")
                                && src.contains(
                                    "let env_mip = spread * f32(textureNumLevels(skybox_tex) - 1u);"
                                ),
                            "{label}: trace must bind the skybox cubemap + filtering sampler \
                             (miss-path env fallback)"
                        );
                        assert!(
                            src.contains("textureSampleLevel(skybox_tex"),
                            "{label}: trace must sample the skybox on a miss \
                             (`textureSampleLevel(skybox_tex`)"
                        );
                        // Edge/travel fades AND hit confidence must mix INTO
                        // the env fallback, not into black; confidence turns
                        // grazing-tangency hit/miss flips into a smooth
                        // transition (comment-pinned in trace.wgsl).
                        assert!(
                            src.contains("mix(env_reflection, hit_reflection, confidence)"),
                            "{label}: trace must blend hits toward the env fallback by \
                             fade * travel_fade * hit_conf"
                        );
                        // The material has given up its own environment
                        // reflection, so no live setting may take the
                        // stand-in away: `intensity` only weighs the traced
                        // scene against it, and `spread_cutoff` only skips
                        // the march.
                        assert!(
                            src.contains("let env_reflection = env_fb * fresnel;")
                                && src.contains("mix(env_fb, hit_color, params.intensity)")
                                && src.contains(
                                    "let march_steps = select(steps, 0, spread > params.spread_cutoff);"
                                )
                                && !src.contains("i < steps;"),
                            "{label}: SSR settings must not weaken the environment fallback"
                        );
                        // Depth is single-sample under every AA mode (MSAA
                        // reads the sample-0 copy, ssr/depth_copy.rs); the
                        // normals stay multisampled under MSAA.
                        assert!(
                            src.contains("var depth_tex: texture_depth_2d")
                                && !src.contains("texture_depth_multisampled_2d"),
                            "{label}: SSR trace must bind a single-sample texture_depth_2d"
                        );
                        assert_eq!(
                            src.contains("texture_multisampled_2d<f32>"),
                            multisampled_geometry,
                            "{label}: SSR trace normals must follow the AA mode"
                        );
                        // Hi-Z variant must bind + traverse the pyramid; linear
                        // must not reference it at all.
                        if trace == SsrTrace::HiZ {
                            assert!(
                                src.contains("var hzb_tex")
                                    && src.contains("textureLoad(hzb_tex, cell, mip).g"),
                                "{label}: Hi-Z SSR must bind hzb_tex and read the closest channel"
                            );
                        } else {
                            assert!(
                                !src.contains("hzb_tex"),
                                "{label}: linear SSR must not reference hzb_tex"
                            );
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn ssr_temporal_shader_validates() {
    // The SSR temporal accumulation (history reproject + neighborhood clamp
    // AFTER the spatial resolve) must naga-validate for every permutation
    // (msaa × reverse_z). Beyond validity, pin the anti-ghosting core: the
    // history sample must be CLAMPED to the 3×3 neighborhood AABB before the
    // blend (comment-pinned in temporal.wgsl — this is what kills
    // camera-motion trails in 1-2 frames), and the reprojection must go
    // through the previous frame's view-projection.
    use crate::render_passes::ssr::shader::cache_key::{
        ShaderCacheKeySsr, ShaderCacheKeySsrTemporal,
    };
    use crate::render_passes::ssr::shader::template::ShaderTemplateSsr;
    for reverse_z in [false, true] {
        {
            let key = ShaderCacheKeySsr::Temporal(ShaderCacheKeySsrTemporal { reverse_z });
            let label = format!("ssr temporal reverse_z={reverse_z}");
            let src = ShaderTemplateSsr::try_from(&key)
                .unwrap_or_else(|e| panic!("{label}: template build failed: {e:?}"))
                .into_source()
                .unwrap_or_else(|e| panic!("{label}: render failed: {e:?}"));
            naga_validate(&src, &label);
            assert!(
                src.contains("fn cs_main("),
                "{label}: temporal module missing `fn cs_main` entry point"
            );
            // The neighborhood clamp — the anti-ghosting core (comment-pinned
            // in the wgsl): history pulled to the current 3×3 AABB.
            assert!(
                src.contains("clamp(hist, nb_min, nb_max)"),
                "{label}: temporal must clamp history to the neighborhood AABB \
                 (`clamp(hist, nb_min, nb_max)`)"
            );
            // Depth reprojection through the previous frame's view-projection.
            assert!(
                src.contains("prev_view_proj"),
                "{label}: temporal must reproject via cam.prev_view_proj"
            );
            // UNGATED blend (comment-pinned in the wgsl): mirror pixels
            // accumulate exactly like glossy ones — the trace cycles the
            // mirror march phase per frame (temporal supersampling of
            // sub-texel silhouettes) and the history blend converges it. A
            // spread gate here would silently discard that information; the
            // motion safety is the neighborhood clamp, not a gate. The
            // descriptor binding stays declared for layout parity.
            assert!(
                src.contains("var reflection_descriptor_tex"),
                "{label}: temporal must keep the reflection descriptor binding \
                 (bind-group-layout parity)"
            );
            assert!(
                src.contains("params.temporal_weight,")
                    && !src.contains("smoothstep(0.0, SSR_SPREAD_GATE, spread)"),
                "{label}: temporal blend must be spread-UNGATED \
                 (mirror pixels accumulate their per-frame phase cycle)"
            );
            // Unconditional clamp (comment-pinned in the wgsl): ghosting
            // dies in 1-2 frames whatever moved. The trace is deterministic
            // for mirrors (bilinear depth), so nothing needs a relaxed clamp
            // to converge.
            assert!(
                src.contains("let hist_clamped = clamp(hist, nb_min, nb_max);")
                    && !src.contains("reproj_px"),
                "{label}: temporal must clamp history unconditionally \
                 (no reprojection gating)"
            );
            // Single-sample under every AA mode: MSAA reads the sample-0 copy
            // (ssr/depth_copy.rs), the cheap texture to load at random.
            assert!(
                src.contains("var depth_tex: texture_depth_2d")
                    && !src.contains("texture_depth_multisampled_2d"),
                "{label}: temporal must bind a single-sample texture_depth_2d"
            );
            // Sky early-out matches the depth convention (reverse-Z far = 0).
            let expect = if reverse_z {
                "depth <= 0.0"
            } else {
                "depth >= 1.0"
            };
            assert!(
                src.contains(expect),
                "{label}: temporal sky test must be `{expect}`"
            );
        }
    }
}

#[test]
fn ssr_debug_views_validate() {
    // Every debug view variant (1 confidence, 2 travel, 3 source, 4 steps)
    // must naga-validate and REPLACE the reflection store with its encoding
    // (comment-pinned in trace.wgsl). Validated on the production-shaped
    // variant (Glossy + HiZ + reverse-Z); debug 0 is covered by the main
    // ssr_shaders_validate sweep.
    use crate::render_passes::ssr::shader::cache_key::{
        ShaderCacheKeySsr, ShaderCacheKeySsrTrace, SsrMode, SsrTrace,
    };
    use crate::render_passes::ssr::shader::template::ShaderTemplateSsr;
    for debug in 1u32..=4 {
        let key = ShaderCacheKeySsr::Trace(ShaderCacheKeySsrTrace {
            mode: SsrMode::Glossy,
            trace: SsrTrace::HiZ,
            half_res: false,
            multisampled_geometry: false,
            reverse_z: true,
            debug,
            bvh: false,
        });
        let label = format!("ssr debug={debug}");
        let src = ShaderTemplateSsr::try_from(&key)
            .unwrap_or_else(|e| panic!("{label}: template build failed: {e:?}"))
            .into_source()
            .unwrap_or_else(|e| panic!("{label}: render failed: {e:?}"));
        naga_validate(&src, &label);
        assert!(
            src.contains("textureStore(out_tex, coords, vec4<f32>(dbg, 1.0));")
                && !src.contains("vec4<f32>(reflection * ssr_own, coverage)"),
            "{label}: debug variant must replace the reflection store with \
             the encoded debug value"
        );
        assert!(
            src.contains("var steps_used: f32 = 0.0;"),
            "{label}: debug variant must track the march iteration count"
        );
    }
}

#[test]
fn ssr_resolve_shader_validates() {
    // The SSR spatial resolve (the edge-aware denoise between trace and
    // composite) must naga-validate for every permutation (msaa × reverse_z).
    // Beyond validity, pin the filter's load-bearing structure: the
    // depth-similarity edge weight (same exp(-|Δz|/sigma) form the composite
    // upsample uses) and the coverage-weighted divide (rgb AND coverage share
    // one weight sum so premultiplied color + fractional coverage stay
    // consistent through the additive blend). Both lines carry comments in
    // resolve.wgsl noting this test pins them.
    use crate::render_passes::ssr::shader::cache_key::{
        ShaderCacheKeySsr, ShaderCacheKeySsrResolve,
    };
    use crate::render_passes::ssr::shader::template::ShaderTemplateSsr;
    for reverse_z in [false, true] {
        {
            let key = ShaderCacheKeySsr::Resolve(ShaderCacheKeySsrResolve { reverse_z });
            let label = format!("ssr resolve reverse_z={reverse_z}");
            let src = ShaderTemplateSsr::try_from(&key)
                .unwrap_or_else(|e| panic!("{label}: template build failed: {e:?}"))
                .into_source()
                .unwrap_or_else(|e| panic!("{label}: render failed: {e:?}"));
            naga_validate(&src, &label);
            assert!(
                src.contains("fn cs_main("),
                "{label}: resolve module missing `fn cs_main` entry point"
            );
            // Depth-similarity edge-stopping term (comment-pinned in the wgsl).
            assert!(
                src.contains("exp(-abs(z_tap - z_center) / sigma)"),
                "{label}: resolve must weight taps by the depth-similarity term \
                 `exp(-abs(z_tap - z_center) / sigma)`"
            );
            // Coverage-weighted divide: rgb + coverage divided by the same
            // weight sum (comment-pinned in the wgsl).
            assert!(
                src.contains("sum / sum_w"),
                "{label}: resolve must divide the accumulated rgb+coverage by \
                 the shared weight sum (`sum / sum_w`)"
            );
            // Mirror passthrough (comment-pinned in the wgsl): the resolve
            // reads the reflection descriptor's spread; mirror pixels
            // (spread < eps) write the CENTER tap unfiltered — a perfect
            // mirror must be pixel-exact through this pass.
            assert!(
                src.contains("var reflection_descriptor_tex"),
                "{label}: resolve must bind the reflection descriptor (spread source)"
            );
            // Mirror pixels get a TIGHT (~1px, scale 0.6) antialiasing
            // kernel — never a passthrough (tangency rows quantize) and
            // NEVER a travel-widened radius (trace alpha rides to ~1 along
            // reflection silhouettes, so travel-widening frays every mirror
            // edge); glossy pixels widen with travel, gated by spread
            // (comment-pinned).
            assert!(
                src.contains("let radius_scale = mix(")
                    && src.contains("0.6,")
                    && src.contains("1.0 + travel * 2.2,")
                    && src.contains("smoothstep(0.0, SSR_SPREAD_GATE, spread),"),
                "{label}: resolve radius must lerp mirror-AA -> travel blur by spread \
                 with NO unconditional travel widening on mirror pixels"
            );
            // Quantization-comb fusing is DIRECTIONAL, two-axis and
            // multi-scale: columns (contacts) stretch taps in x, rows
            // (curved-silhouette apex) stretch in y, proportional to the
            // detected scale — and the periodicity discriminator
            // (`- dev(±2d)`) must exempt isolated THIN features (a reflected
            // thin ring) from fusing. Nothing else widens a mirror pixel
            // (comment-pinned in the wgsl).
            assert!(
                src.contains("var amt_x = 0.0;")
                    && src.contains("var amt_y = 0.0;")
                    && src.contains("- length(center.rgb - (xm2 + xp2) * 0.5)")
                    && src.contains("- length(center.rgb - (ym2 + yp2) * 0.5)")
                    && src.contains("1.0 + amt_x * 3.0")
                    && src.contains("1.0 + amt_y * 3.0")
                    && src.contains("tap_offsets[i] * radius_scale * stretch"),
                "{label}: resolve must fuse quantization combs via the two-axis \
                 multi-scale comb detector with the thin-feature periodicity guard"
            );
            // The gate constant is shared prose-tagged across shader files
            // (resolve / temporal / brdf_pbr) — grep "ssr-spread-gate".
            assert!(
                src.contains("ssr-spread-gate"),
                "{label}: resolve must define its SSR_SPREAD_GATE with the \
                 `ssr-spread-gate` sync tag"
            );
            // Single-sample under every AA mode: MSAA reads the sample-0 copy
            // (ssr/depth_copy.rs), the cheap texture to load at random.
            assert!(
                src.contains("var depth_tex: texture_depth_2d")
                    && !src.contains("texture_depth_multisampled_2d"),
                "{label}: resolve must bind a single-sample texture_depth_2d"
            );
            // Sky early-out matches the depth convention (reverse-Z far = 0).
            let expect = if reverse_z {
                "center_depth <= 0.0"
            } else {
                "center_depth >= 1.0"
            };
            assert!(
                src.contains(expect),
                "{label}: resolve sky test must be `{expect}`"
            );
        }
    }
}

#[test]
fn ssr_composite_shader_validates() {
    // M4b: the SSR composite pass is a plain function-built WGSL string (NOT
    // part of the `ShaderTemplateSsr` naga suite above), so validate it here.
    // Its depth is the single-sample view every SSR stage reads.
    use crate::render_passes::ssr::composite::shader_source;
    for reverse_z in [false, true] {
        let label = format!("ssr composite reverse_z={reverse_z}");
        let src = shader_source(reverse_z);
        naga_validate(&src, &label);
        // The sky early-out must match the depth convention: reverse-Z
        // clears to 0 at the far plane, forward-Z to 1.
        let expect = if reverse_z {
            "center_depth <= 0.0"
        } else {
            "center_depth >= 1.0"
        };
        assert!(
            src.contains(expect),
            "{label}: composite sky test must be `{expect}`"
        );
        assert!(
            src.contains("fn frag_main("),
            "{label}: composite module missing `fn frag_main` entry point"
        );
        assert!(
            src.contains("var depth_tex: texture_depth_2d"),
            "{label}: composite must bind a single-sample texture_depth_2d"
        );
    }
}

#[test]
fn ssr_depth_copy_shader_validates() {
    // Under MSAA, SSR reads sample 0 of depth from a single-sample copy. The
    // copy must read sample 0 (what every SSR stage read before) and write it
    // as fragment depth.
    use crate::render_passes::ssr::depth_copy::SHADER_SOURCE;
    naga_validate(SHADER_SOURCE, "ssr depth copy");
    assert!(
        SHADER_SOURCE.contains("var src_tex: texture_depth_multisampled_2d")
            && SHADER_SOURCE.contains("textureLoad(src_tex, vec2<i32>(pos.xy), 0)")
            && SHADER_SOURCE.contains("@builtin(frag_depth) f32"),
        "ssr depth copy must write sample 0 of the multisampled depth as frag_depth"
    );
}

/// A.4: the decal compute pass unpacks a flat `texture_index` with a templated
/// stride (`% {{ texture_pool_layers_per_array }}u`); validate the shader compiles
/// for a non-64 stride (256 = a real device `max_texture_array_layers`) so the
/// substitution can never regress to invalid WGSL.
#[test]
fn decal_shader_validates_with_templated_layer_stride() {
    for msaa in [None, Some(4)] {
        for stride in [256u32, 2048u32] {
            for reverse_z in [false, true] {
                let key = ShaderCacheKeyMaterialDecal {
                    msaa_sample_count: msaa,
                    texture_pool_arrays_len: 1,
                    texture_pool_samplers_len: 1,
                    texture_pool_layers_per_array: stride,
                    reverse_z,
                };
                let label = format!("decal msaa={msaa:?} stride={stride} reverse_z={reverse_z}");
                let src = ShaderTemplateMaterialDecal::try_from(&key)
                    .unwrap_or_else(|e| panic!("{label}: template build failed: {e:?}"))
                    .into_source()
                    .unwrap_or_else(|e| panic!("{label}: render failed: {e:?}"));
                assert!(
                    src.contains(&format!("% {stride}u")) && src.contains(&format!("/ {stride}u")),
                    "{label}: expected the templated stride in the unpacking math"
                );
                // 003: the sky skip must match the depth clear value of the
                // convention (reverse-Z clears to 0.0, forward-Z to 1.0).
                if reverse_z {
                    assert!(
                        src.contains("depth <= 0.0"),
                        "{label}: reverse-Z sky skip must test depth <= 0.0"
                    );
                } else {
                    assert!(
                        src.contains("depth >= 1.0"),
                        "{label}: forward-Z sky skip must test depth >= 1.0"
                    );
                }
                naga_validate(&src, &label);
            }
        }
    }
}

/// The decal classify shader's HZB occlusion gate is depth-convention-aware
/// (003): under reverse-Z "closest" is the numerical MAX corner depth and the
/// HZB stores the min-reduced (farthest) occluder bound, so the drop test
/// inverts. Before this axis existed the forward-Z gate ran under reverse-Z
/// and dropped EVERY decal whose screen footprint touched the sky (hzb min =
/// 0.0 clear) — i.e. all of them: the editor rendered no decals at all.
/// Validate all four template variants and pin the gate's comparison
/// direction + the mip-selection formula (the old `31u - firstLeadingBit`
/// computed count-leading-zeros and always picked the coarsest mip).
#[test]
fn decal_classify_shader_validates_for_both_depth_conventions() {
    use crate::render_passes::material_decal::classify::shader::{
        cache_key::ShaderCacheKeyDecalClassify, template::ShaderTemplateDecalClassify,
    };
    for hzb_enabled in [false, true] {
        for reverse_z in [false, true] {
            let key = ShaderCacheKeyDecalClassify {
                hzb_enabled,
                reverse_z,
            };
            let label = format!("decal classify hzb={hzb_enabled} reverse_z={reverse_z}");
            let src = ShaderTemplateDecalClassify::try_from(&key)
                .unwrap_or_else(|e| panic!("{label}: template build failed: {e:?}"))
                .into_source()
                .unwrap_or_else(|e| panic!("{label}: render failed: {e:?}"));
            naga_validate(&src, &label);
            if hzb_enabled {
                assert!(
                    !src.contains("31u - firstLeadingBit"),
                    "{label}: mip selection must use firstLeadingBit (floor log2), \
                     not its count-leading-zeros dual"
                );
                if reverse_z {
                    assert!(
                        src.contains("closest_depth = max(closest_depth"),
                        "{label}: reverse-Z closest corner depth is the numerical max"
                    );
                    assert!(
                        src.contains("closest_depth < hzb_bound"),
                        "{label}: reverse-Z occlusion gate must drop when closest \
                         depth is numerically SMALLER than the HZB min-bound"
                    );
                } else {
                    assert!(
                        src.contains("closest_depth = min(closest_depth"),
                        "{label}: forward-Z closest corner depth is the numerical min"
                    );
                    assert!(
                        src.contains("closest_depth > hzb_bound"),
                        "{label}: forward-Z occlusion gate must drop when closest \
                         depth is numerically GREATER than the HZB max-bound"
                    );
                }
            } else {
                assert!(
                    !src.contains("hzb_texture"),
                    "{label}: HZB binding must be absent when the gate is off"
                );
            }
        }
    }
}

/// Axis 1 (optimization sweep, plan 006 — git history): bloom went content/config-lazy — its 4 compute
/// shaders no longer compile at boot (only when `post_processing.bloom` turns
/// on), so on-device boot validation no longer covers them. Keep them
/// natively validated here: every pyramid step (prefilter / downsample /
/// tent upsample, all routed through the `BloomDownsample` cache key) and
/// the combine must parse + validate and carry the compute entry point.
/// The SMAA pre-pass shaders are config-lazy like bloom (compiled only when
/// `anti_aliasing.smaa` turns on) — keep them natively validated: both steps
/// must parse + validate and carry the compute entry point, and the weights
/// pass must keep its bounded search (the reference SearchTex replacement).
#[test]
fn display_shaders_validate() {
    use crate::post_process::ToneMapping;
    use crate::render_passes::display::shader::{
        cache_key::ShaderCacheKeyDisplay, template::ShaderTemplateDisplay,
    };

    let hook: std::sync::Arc<str> = "fn custom_grade(input: GradeInput) -> vec3<f32> {\n    \
         let away = length(input.position / input.resolution - input.uv) * input.time;\n    \
         return input.color * input.params[0].rgb + input.params[1].w + away;\n}"
        .into();
    // Whether there is a grade, a LUT in it, a shader in it.
    let grades = [
        (false, false, None),
        (true, false, None),
        (true, true, None),
        (true, false, Some(&hook)),
        (true, true, Some(&hook)),
    ];
    for (supersample, (grade, lut, grade_shader)) in [false, true]
        .into_iter()
        .flat_map(|supersample| grades.map(|grade| (supersample, grade)))
    {
        for tonemapping in [
            ToneMapping::KhronosNeutralPbr,
            ToneMapping::Aces,
            ToneMapping::None,
        ] {
            let label = format!(
                "display supersample={supersample} grade={grade} lut={lut} shader={} \
                 tonemapping={tonemapping:?}",
                grade_shader.is_some()
            );
            let src = ShaderTemplateDisplay::try_from(&ShaderCacheKeyDisplay {
                tonemapping,
                supersample,
                grade,
                lut,
                grade_shader: grade_shader.cloned(),
            })
            .unwrap_or_else(|e| panic!("{label}: template dispatch failed: {e:?}"))
            .into_source()
            .unwrap_or_else(|e| panic!("{label}: render failed: {e:?}"));
            naga_validate(&src, &label);
            // Each part of the grade is in the shader only when it is used.
            assert_eq!(src.contains("fn color_grade"), grade, "{label}");
            assert_eq!(src.contains("lut_texture"), lut, "{label}");
            assert_eq!(
                src.contains("custom_grade"),
                grade_shader.is_some(),
                "{label}"
            );
            assert_eq!(
                src.contains("GradeInput"),
                grade_shader.is_some(),
                "{label}"
            );
            assert_eq!(
                src.contains("lut_domain_min: vec3"),
                lut || grade_shader.is_some(),
                "{label}"
            );
            // The 1:1 variant must keep its exact single textureLoad (the
            // byte-identical default path); the supersample variant carries
            // the 4-tap manual bilinear instead.
            let loads = src.matches("textureLoad(composite_texture").count();
            if supersample {
                assert_eq!(loads, 4, "{label}: expected 4-tap bilinear, got {loads}");
            } else {
                assert_eq!(loads, 1, "{label}: expected single 1:1 load, got {loads}");
            }
        }
    }
}

#[test]
fn smaa_shaders_validate() {
    use crate::render_passes::smaa::shader::{
        cache_key::{ShaderCacheKeySmaa, SmaaStep},
        template::ShaderTemplateSmaa,
    };

    for step in [SmaaStep::Edges, SmaaStep::Weights] {
        let label = format!("smaa step={step:?}");
        let src = ShaderTemplateSmaa::try_from(&ShaderCacheKeySmaa { step })
            .unwrap_or_else(|e| panic!("{label}: template dispatch failed: {e:?}"))
            .into_source()
            .unwrap_or_else(|e| panic!("{label}: render failed: {e:?}"));
        naga_validate(&src, &label);
        assert!(
            src.contains("fn main("),
            "{label}: module missing `fn main` entry point"
        );
        if matches!(step, SmaaStep::Weights) {
            assert!(
                src.contains("SMAA_MAX_SEARCH_STEPS"),
                "{label}: bounded edge search (SMAA_MAX_SEARCH_STEPS) missing"
            );
            assert!(
                src.contains("area_tex") && src.contains("search_tex"),
                "{label}: reference AreaTex/SearchTex bindings missing"
            );
        }
    }
}

#[test]
fn bloom_shaders_validate() {
    use crate::render_passes::bloom::shader::{
        cache_key::{BloomPyramidStep, ShaderCacheKeyBloomDownsample},
        template::{ShaderTemplateBloomCombine, ShaderTemplateBloomDownsample},
    };

    // The 9-tap tent kernel in upsample.wgsl + combine.wgsl uses weights
    // (1 2 1 / 2 4 2 / 1 2 1) with a `(1.0 / 16.0)` normalization — pin that
    // the taps sum to exactly the divisor so the filter stays
    // energy-preserving if the kernel is ever edited (edit both together).
    const TENT9_WEIGHTS: [f32; 9] = [1.0, 2.0, 1.0, 2.0, 4.0, 2.0, 1.0, 2.0, 1.0];
    const TENT9_DIVISOR: f32 = 16.0;
    assert_eq!(
        TENT9_WEIGHTS.iter().sum::<f32>(),
        TENT9_DIVISOR,
        "tent9 kernel weights must sum to the shader's normalization divisor"
    );

    for step in [
        BloomPyramidStep::Prefilter,
        BloomPyramidStep::Downsample,
        BloomPyramidStep::Upsample,
    ] {
        let label = format!("bloom pyramid step={step:?}");
        let src = ShaderTemplateBloomDownsample::try_from(&ShaderCacheKeyBloomDownsample { step })
            .unwrap_or_else(|e| panic!("{label}: template dispatch failed: {e:?}"))
            .into_source()
            .unwrap_or_else(|e| panic!("{label}: render failed: {e:?}"));
        naga_validate(&src, &label);
        assert!(
            src.contains("fn cs_main("),
            "{label}: bloom module missing `fn cs_main` entry point"
        );
        if matches!(step, BloomPyramidStep::Upsample) {
            assert!(
                src.contains("(1.0 / 16.0)"),
                "{label}: tent9 normalization (1/16, matching TENT9_DIVISOR) missing"
            );
            assert!(
                src.contains("textureLoad(src_prev"),
                "{label}: upsample must accumulate onto the down-pyramid base"
            );
        }
    }

    let src = ShaderTemplateBloomCombine
        .into_source()
        .expect("bloom combine: render failed");
    naga_validate(&src, "bloom combine");
    assert!(
        src.contains("fn cs_main("),
        "bloom combine: module missing `fn cs_main` entry point"
    );
    assert!(
        src.contains("(1.0 / 16.0)"),
        "bloom combine: tent9 normalization (1/16, matching TENT9_DIVISOR) missing"
    );
    assert!(
        src.contains("textureNumLevels(pyramid)"),
        "bloom combine: scatter-weight normalization must span every pyramid level"
    );
}

/// Axis 1 (optimization sweep, plan 006 — git history): the cluster-LOD cut + compaction went
/// content-lazy — they no longer compile at boot (only at the first commit
/// with a resident cluster mesh), so the "creating the pipeline validates
/// `cluster_cut.wgsl` on-device" boot checkpoint moved to that commit. Keep
/// every variant natively validated here: cut with paging off/on plus the
/// compaction.
#[cfg(feature = "lod")]
#[test]
fn cluster_lod_shaders_validate() {
    use crate::render_passes::cluster_lod::shader::template::{
        ShaderTemplateClusterCompaction, ShaderTemplateClusterCut,
    };
    for paging in [false, true] {
        let label = format!("cluster cut paging={paging}");
        let src = ShaderTemplateClusterCut { paging }
            .into_source()
            .unwrap_or_else(|e| panic!("{label}: render failed: {e:?}"));
        naga_validate(&src, &label);
        assert!(
            src.contains("fn cs_main("),
            "{label}: cluster cut missing `fn cs_main` entry point"
        );
    }
    let src = ShaderTemplateClusterCompaction
        .into_source()
        .expect("cluster compaction: render failed");
    naga_validate(&src, "cluster compaction");
    assert!(
        src.contains("fn cs_main("),
        "cluster compaction: module missing `fn cs_main` entry point"
    );
}

/// The MSAA edge accumulator has ONE slot stride, and all three shaders that
/// index the region must agree on it: classify's per-edge clear, the two
/// accumulate writers (material arm in `compute.wgsl`, sky arm in
/// `skybox_primary.wgsl`), and `final_blend`'s resolve. The stride is keyed on
/// SSR — 8 words (32 B, Karis color + weight, then the SSR descriptor sums)
/// when on, 4 words (16 B, color only; the descriptor half is NOT ALLOCATED)
/// when off. See `accumulator_slot_bytes` in edge_buffers.rs.
///
/// REGRESSION: `skybox_primary.wgsl` hardcoded `* 8u` and unconditionally wrote
/// words 4..8. With SSR OFF (the default) the buffer is narrow, so the sky
/// writer indexed at double stride and ran 4 words past its slot — into a
/// DIFFERENT edge pixel's region. `edge_pixel_id` comes from an `atomicAdd` in
/// classify, so which pixel got corrupted was reshuffled every frame and
/// geometry↔sky silhouettes flickered with a completely static camera. It was
/// invisible with SSR ON, where 8 is the correct stride. `final_blend` already
/// had this assertion, which is exactly why its stride stayed correct.
#[test]
fn skybox_edge_accumulator_stride_tracks_the_ssr_axis() {
    for write_ssr_descriptor in [false, true] {
        let mut key = first_party_key(
            MaterialShaderId::SKYBOX,
            ShadingBase::Pbr,
            true, // owns_skybox → renders skybox_primary.wgsl
            Some(4),
            false,
        );
        key.write_ssr_descriptor = write_ssr_descriptor;
        let label = format!("skybox_primary ssr={write_ssr_descriptor}");
        let src = render(&key, &label);

        let stride = if write_ssr_descriptor { "8u" } else { "4u" };
        assert!(
            src.contains(&format!("(edge_pixel_id * 4u + slot_index) * {stride}")),
            "{label}: sky edge writer must use the {stride}-word accumulator \
             stride — a hardcoded stride corrupts a neighbouring edge pixel's \
             slot and flickers silhouettes frame to frame"
        );

        // The descriptor half only exists in the wide layout. Writing it when
        // narrow is the out-of-bounds half of the same bug.
        let writes_descriptor = src.contains("edge_data[accum_word_index + 7u] = 0u;");
        assert_eq!(
            writes_descriptor, write_ssr_descriptor,
            "{label}: sky writer must zero the SSR descriptor words IFF the \
             wide layout allocated them"
        );
    }
}

// ---------------------------------------------------------------------------
// Effects pass — atmosphere
// ---------------------------------------------------------------------------

/// Strip `//` and `/* */` comments so a test can assert on emitted CODE rather
/// than on prose. Shared includes legitimately *mention* features they're
/// shared with — `depth.wgsl` explains that it serves DoF and atmosphere both —
/// and a comment costs nothing to compile.
fn strip_wgsl_comments(src: &str) -> String {
    let mut out = String::with_capacity(src.len());
    let bytes = src.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
        } else if bytes[i] == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(bytes.len());
        } else {
            out.push(bytes[i] as char);
            i += 1;
        }
    }
    out
}

/// Renders the effects compute shader for a cache key. Panics with the
/// template error on failure, like `render` does for materials.
fn render_effects(key: &ShaderCacheKeyEffects, label: &str) -> String {
    ShaderTemplateEffects::try_from(key)
        .unwrap_or_else(|e| panic!("{label}: effects template build failed: {e:?}"))
        .into_source()
        .unwrap_or_else(|e| panic!("{label}: effects template render failed: {e:?}"))
}

fn effects_key(
    atmosphere: AtmospherePhase,
    dof: bool,
    bloom_phase: BloomPhase,
    msaa: bool,
    reverse_z: bool,
) -> ShaderCacheKeyEffects {
    ShaderCacheKeyEffects {
        smaa_anti_alias: false,
        multisampled_geometry: msaa,
        bloom_phase,
        dof,
        atmosphere,
        reverse_z,
        taa_post: false,
    }
}

/// Every effects variant across the atmosphere × dof × bloom × msaa ×
/// reverse-z × smaa matrix must be valid WGSL, with the entry points the
/// pipelines name (`main`, plus `dof_prepare` exactly when DoF is on).
///
/// The atmosphere include is what makes this matrix worth walking: it needs
/// `load_depth` / `linearize_depth`, which used to live inside `dof.wgsl` and
/// are now in `depth.wgsl` gated on `dof || atmosphere`. Get that condition
/// wrong in either direction and you get an undefined function (haze without
/// DoF) or a duplicate definition (both on) — neither of which shows up until
/// a real pipeline compile in a browser.
#[test]
fn effects_variants_are_valid_wgsl() {
    for atmosphere in [
        AtmospherePhase::None,
        AtmospherePhase::Analytic,
        AtmospherePhase::Volumetric,
    ] {
        for dof in [false, true] {
            for bloom_phase in [BloomPhase::None, BloomPhase::Blend] {
                for msaa in [false, true] {
                    for reverse_z in [false, true] {
                        let label = format!(
                            "effects atmosphere={atmosphere:?} dof={dof} \
                             bloom={bloom_phase:?} msaa={msaa} reverse_z={reverse_z}"
                        );
                        for smaa_anti_alias in [false, true] {
                            // TAA excludes MSAA and SMAA.
                            let taa_posts: &[bool] = if msaa || smaa_anti_alias {
                                &[false]
                            } else {
                                &[false, true]
                            };
                            for &taa_post in taa_posts {
                                let label =
                                    format!("{label} smaa={smaa_anti_alias} taa_post={taa_post}");
                                let key = ShaderCacheKeyEffects {
                                    smaa_anti_alias,
                                    taa_post,
                                    ..effects_key(atmosphere, dof, bloom_phase, msaa, reverse_z)
                                };
                                let src = render_effects(&key, &label);
                                naga_validate(&src, &label);
                                assert!(src.contains("fn main("), "{label}: no `main`");
                                assert_eq!(src.contains("fn dof_prepare("), dof, "{label}");
                                let reads_depth = dof || atmosphere != AtmospherePhase::None;
                                assert_eq!(
                                    src.contains("load_depth_post("),
                                    taa_post && reads_depth,
                                    "{label}: the post-size depth read exists exactly under TAA"
                                );
                            }
                        }
                    }
                }
            }
        }
    }
}

/// `load_depth_post` (TAA, effects at output size): the 2x2 render texels it
/// reads must be the ones whose unjittered sample positions bracket the
/// output pixel's centre, at every scale and jitter. A CPU mirror of the
/// WGSL's index maths, pinned to the WGSL text so the two cannot drift.
#[test]
fn load_depth_post_reads_the_texels_around_the_output_pixel() {
    let src = render_effects(
        &ShaderCacheKeyEffects {
            taa_post: true,
            ..effects_key(
                AtmospherePhase::Analytic,
                true,
                BloomPhase::None,
                false,
                true,
            )
        },
        "effects taa_post",
    );
    assert!(src.contains(
        "let pos = (vec2<f32>(q) + 0.5) * vec2<f32>(render) / post + camera_raw.jitter.xy - 0.5;"
    ));
    assert!(
        src.contains("return max(max(d00, d10), max(d01, d11));"),
        "reverse-Z keeps the nearest"
    );
    // Mirror (one axis; the other is the same formula).
    let first_texel = |q: u32, render: u32, post: u32, jitter: f32| -> i32 {
        ((q as f32 + 0.5) * render as f32 / post as f32 + jitter - 0.5).floor() as i32
    };
    for (render, post) in [(1920u32, 1920u32), (1286, 1920), (1114, 1920), (960, 1920)] {
        for jitter in [-0.5f32, -0.37, -0.1, 0.0, 0.21, 0.49] {
            for q in [1u32, 7, 333, post / 2, post - 2] {
                let p0 = first_texel(q, render, post, jitter);
                // Render texel p holds the scene at unjittered p + 0.5 - j.
                let centre = (q as f32 + 0.5) * render as f32 / post as f32;
                let lo = p0 as f32 + 0.5 - jitter;
                let hi = lo + 1.0;
                assert!(
                    lo <= centre + 1e-4 && centre <= hi + 1e-4,
                    "render {render} post {post} jitter {jitter} q {q}: texels {p0}..={} \
                     sample {lo}..{hi} do not bracket {centre}",
                    p0 + 1
                );
            }
        }
    }
}

/// `enabled` is the STRUCTURAL axis: haze off must compile to a shader with no
/// fog term and no haze uniform at all. "Zero cost when off" is a claim about
/// the emitted code, so assert on the emitted code — a live-uniform
/// implementation that multiplied by a zero density would pass a screenshot
/// test and fail this one.
#[test]
fn atmosphere_term_is_present_only_when_enabled() {
    for dof in [false, true] {
        for atmosphere in [
            AtmospherePhase::None,
            AtmospherePhase::Analytic,
            AtmospherePhase::Volumetric,
        ] {
            let label = format!("effects atmosphere={atmosphere:?} dof={dof}");
            let src = render_effects(
                &effects_key(atmosphere, dof, BloomPhase::None, false, false),
                &label,
            );

            assert_eq!(
                src.contains("apply_atmosphere("),
                atmosphere == AtmospherePhase::Analytic,
                "{label}: the ANALYTIC fog term must be compiled in for exactly \
                 that phase — the volumetric path replaces it, so compiling both \
                 would extinguish the air twice"
            );
            assert_eq!(
                src.contains("atmosphere_params"),
                atmosphere != AtmospherePhase::None,
                "{label}: the haze uniform must be declared on BOTH haze paths \
                 (they describe the same medium) and on neither when off"
            );

            // "Zero cost when off" as a property of the emitted code, not a
            // claim: with haze off the word doesn't appear in the shader AT
            // ALL — no include, no uniform, no branch, nothing to fold away
            // and nothing for a driver to get wrong. A live-uniform
            // implementation multiplying by zero density would satisfy every
            // screenshot and fail here.
            if atmosphere == AtmospherePhase::None {
                let code = strip_wgsl_comments(&src).to_lowercase();
                assert!(
                    !code.contains("atmosphere"),
                    "{label}: haze off must emit CODE with no trace of \
                     atmosphere in it"
                );
            }

            // The volumetric arm is a DIFFERENT function and a different
            // binding pair from the analytic one. Pinning both directions is
            // what stops a regression that silently swaps the froxel composite
            // for the per-pixel fog: same medium, same colour, plausible
            // screenshot — and no beams.
            assert_eq!(
                src.contains("apply_atmosphere_volumetric("),
                atmosphere == AtmospherePhase::Volumetric,
                "{label}: the froxel composite must be compiled in for exactly \
                 the volumetric phase"
            );
            assert_eq!(
                src.contains("volumetric_sampler"),
                atmosphere == AtmospherePhase::Volumetric,
                "{label}: the volume's trilinear sampler must be declared IFF \
                 the froxel composite is compiled in — a nearest fetch is what \
                 makes the beams a staircase"
            );

            // The shared depth helpers come in for EITHER consumer, exactly
            // once. Two copies is a WGSL redefinition error; zero is an
            // undefined call from whichever consumer is on.
            assert_eq!(
                src.matches("fn linearize_depth(").count(),
                usize::from(dof || atmosphere != AtmospherePhase::None),
                "{label}: linearize_depth must be defined exactly once when \
                 either DoF or atmosphere needs it, and not at all otherwise"
            );

            // Same shape, one layer up: the MEDIUM math is shared by both haze
            // paths (the analytic one integrates the whole ray, the volumetric
            // one integrates past its froxel volume), so it must land exactly
            // once for either and never for neither.
            assert_eq!(
                src.matches("fn atmosphere_optical_depth(").count(),
                usize::from(atmosphere != AtmospherePhase::None),
                "{label}: the shared medium math must be defined exactly once \
                 for either haze path — two copies is a WGSL redefinition, \
                 zero is an undefined call"
            );

            // The volumetric path must actually CONTINUE the medium past its
            // far plane. Without this call the composite clamps to the last
            // slice, the air ends at `volumetric_distance`, and a knob
            // documented as a cost/quality budget silently becomes an art
            // knob — shrinking it to buy z-resolution removes haze.
            //
            // Note this is not double-fogging: the analytic tail covers
            // [volume_far, surface], a segment the volume does not.
            // `dist - dist_in_volume` IS the disjoint tail: total ray length
            // minus the part the volume covered. Pinning that expression pins
            // the semantics rather than the formatting.
            assert_eq!(
                strip_wgsl_comments(&src).contains("dist - dist_in_volume"),
                atmosphere == AtmospherePhase::Volumetric,
                "{label}: the volumetric composite must integrate the medium \
                 BEYOND the froxel volume analytically, over exactly the \
                 segment the volume did not cover"
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Volumetrics
// ---------------------------------------------------------------------------

/// Both volumetrics stages must be valid WGSL under both depth conventions.
///
/// This is the pass's main non-browser safety net, and it earns its keep: the
/// stage bodies call into THREE shared includes they don't own (`light_access`,
/// `froxel_walk`, the shadow bind-group + sampling machinery). A signature
/// drift in any of them is an undefined-function error that would otherwise
/// surface only as a pipeline-compile failure in a browser.
#[test]
fn volumetrics_shaders_validate() {
    use crate::render_passes::volumetrics::shader::cache_key::{
        ShaderCacheKeyVolumetrics, VolumetricsStage,
    };
    use crate::render_passes::volumetrics::shader::template::ShaderTemplateVolumetrics;

    for stage in [VolumetricsStage::Inject, VolumetricsStage::Integrate] {
        for reverse_z in [false, true] {
            for temporal in [false, true] {
                let label = format!(
                    "volumetrics stage={stage:?} reverse_z={reverse_z} temporal={temporal}"
                );
                let key = ShaderCacheKeyVolumetrics {
                    stage,
                    reverse_z,
                    temporal,
                };
                let src = ShaderTemplateVolumetrics::try_from(&key)
                    .unwrap_or_else(|e| panic!("{label}: template build failed: {e:?}"))
                    .into_source()
                    .unwrap_or_else(|e| panic!("{label}: template render failed: {e:?}"));
                naga_validate(&src, &label);
            }
        }
    }
}

/// The volume must walk lights through the SHARED froxel enumeration, not a
/// private copy. If someone reimplements the walk here, the medium and the
/// surfaces can disagree about which lights are in a column — the exact
/// failure `froxel_walk.wgsl`'s "SINGLE SOURCE OF TRUTH" header exists to
/// prevent, and one that looks like plausible art rather than a bug.
#[test]
fn volumetrics_inject_uses_the_shared_froxel_walk() {
    use crate::render_passes::volumetrics::shader::cache_key::{
        ShaderCacheKeyVolumetrics, VolumetricsStage,
    };
    use crate::render_passes::volumetrics::shader::template::ShaderTemplateVolumetrics;

    let key = ShaderCacheKeyVolumetrics {
        stage: VolumetricsStage::Inject,
        reverse_z: true,
        temporal: false,
    };
    let src = ShaderTemplateVolumetrics::try_from(&key)
        .unwrap()
        .into_source()
        .unwrap();

    for needle in [
        "froxel_base_for_pixel(",
        "froxel_light_count(",
        "get_directional_light_index(",
        "sample_shadow_descriptor(",
    ] {
        assert!(
            src.contains(needle),
            "volumetrics inject must call the shared `{needle}` — a private \
             reimplementation lets the medium and the surfaces disagree"
        );
    }
}

/// The injected source term must ADD the ambient in-scatter to the light walk,
/// not multiply the walk by it.
///
/// Without the additive term, air that no punctual light reaches is a pure
/// absorber: the volumetric mode fades a distant surface to BLACK where the
/// analytic mode fades it to `color`. Measured on the dance-off stage at 25 m,
/// the same medium rendered at mean luma 14.5 volumetric vs 50.6 analytic —
/// a 3.5x disagreement between two modes documented as "the same air,
/// integrated differently".
///
/// Asserted on the rendered source with comments stripped, so it pins code
/// rather than the paragraph above it.
#[test]
fn volumetrics_inject_adds_ambient_inscatter() {
    use crate::render_passes::volumetrics::shader::cache_key::{
        ShaderCacheKeyVolumetrics, VolumetricsStage,
    };
    use crate::render_passes::volumetrics::shader::template::ShaderTemplateVolumetrics;

    let key = ShaderCacheKeyVolumetrics {
        stage: VolumetricsStage::Inject,
        reverse_z: true,
        temporal: false,
    };
    let src = ShaderTemplateVolumetrics::try_from(&key)
        .unwrap()
        .into_source()
        .unwrap();
    let code = strip_wgsl_comments(&src);

    assert!(
        code.contains("(scattered + volumetric_params.scattering_color) * density"),
        "volumetrics inject must form its source term as \
         `(lights + color) * density`. `scattered *= color * density` — the \
         original shape — drops the ambient in-scatter entirely and makes the \
         volumetric mode disagree with the analytic one on the same medium."
    );
}

/// The MEDIUM must be sampled at the froxel's fixed centre, never at the
/// jittered point — on every variant.
///
/// This is a regression pin for a self-inflicted whole-frame flicker. The
/// first temporal implementation evaluated density at the jittered sample
/// point, and because the alpha channel is deliberately NOT accumulated across
/// frames, every froxel's extinction — and therefore every pixel's
/// transmittance — changed on every frame. It reads as the whole image
/// pulsing, and it is most obvious exactly where the image is brightest.
///
/// Lighting at the jittered point, medium at the centre. Both halves asserted,
/// because swapping them back compiles and looks plausible in a screenshot.
#[test]
fn volumetrics_samples_medium_at_the_froxel_centre() {
    use crate::render_passes::volumetrics::shader::cache_key::{
        ShaderCacheKeyVolumetrics, VolumetricsStage,
    };
    use crate::render_passes::volumetrics::shader::template::ShaderTemplateVolumetrics;

    for temporal in [false, true] {
        let key = ShaderCacheKeyVolumetrics {
            stage: VolumetricsStage::Inject,
            reverse_z: true,
            temporal,
        };
        let code = strip_wgsl_comments(
            &ShaderTemplateVolumetrics::try_from(&key)
                .unwrap()
                .into_source()
                .unwrap(),
        );

        assert!(
            code.contains("froxel_medium_density(froxel_center_world(gid.xy, gid.z).y)"),
            "temporal={temporal}: density must be evaluated at the froxel \
             CENTRE. Sampling it at the jittered point flickers the extinction \
             every frame, because alpha is not temporally accumulated."
        );
        assert!(
            code.contains("froxel_sample_world(gid.xy, gid.z)"),
            "temporal={temporal}: the LIGHTING must be evaluated at the \
             jittered sample point — that is what the jitter is for."
        );
    }
}

/// `temporal` is a STRUCTURAL axis, and this pins both halves of that claim.
///
/// The temporal variant must carry the reprojection and the history sampler;
/// the non-temporal one must carry NEITHER — not a sampler it never uses, not
/// a dead reprojection branch. The sampler is the load-bearing half: it sits
/// in group 0's bind-group LAYOUT, so if it leaked into the non-temporal
/// variant the two would share a pipeline layout and the axis would stop being
/// structural at all.
#[test]
fn volumetrics_temporal_is_structural() {
    use crate::render_passes::volumetrics::shader::cache_key::{
        ShaderCacheKeyVolumetrics, VolumetricsStage,
    };
    use crate::render_passes::volumetrics::shader::template::ShaderTemplateVolumetrics;

    for temporal in [false, true] {
        let key = ShaderCacheKeyVolumetrics {
            stage: VolumetricsStage::Inject,
            reverse_z: true,
            temporal,
        };
        let code = strip_wgsl_comments(
            &ShaderTemplateVolumetrics::try_from(&key)
                .unwrap()
                .into_source()
                .unwrap(),
        );

        // Note `prev_view_projection` alone is NOT a valid probe: it is a
        // FIELD on the shared `CameraRaw`, declared in every variant. What
        // must be temporal-only is its USE.
        for needle in [
            "history_sampler",
            "reproject_history(",
            "camera_raw.prev_view_projection *",
        ] {
            assert_eq!(
                code.contains(needle),
                temporal,
                "temporal={temporal}: `{needle}` must be present iff temporal"
            );
        }
    }

    // INTEGRATE marches an already-injected volume. It must not grow a history
    // read on either variant — the accumulation happens once, in inject, or it
    // is applied twice.
    for temporal in [false, true] {
        let key = ShaderCacheKeyVolumetrics {
            stage: VolumetricsStage::Integrate,
            reverse_z: true,
            temporal,
        };
        let code = strip_wgsl_comments(
            &ShaderTemplateVolumetrics::try_from(&key)
                .unwrap()
                .into_source()
                .unwrap(),
        );
        assert!(
            !code.contains("reproject_history("),
            "temporal={temporal}: integrate must never reproject"
        );
    }
}

/// The shadow-denoise blur (shared-memory tiled) validates at every supported
/// radius, both depth conventions, both MSAA depth bindings, and the 1- and
/// 4-layer packings. The workgroup arrays are sized from the radius, so an
/// off-by-one in the tile math would show up here as an array-size mismatch.
#[test]
fn shadow_blur_shaders_validate() {
    use crate::render_passes::material_prep::shader::cache_key::ShaderCacheKeyShadowBlur;
    use crate::render_passes::material_prep::shader::template::ShaderTemplateShadowBlur;
    use crate::shadows::ShadowsConfig;

    for radius in ShadowsConfig::DENOISE_RADIUS_MIN..=ShadowsConfig::DENOISE_RADIUS_MAX {
        for msaa_sample_count in [None, Some(4)] {
            for reverse_z in [false, true] {
                for max_shadow_casters in [4, 16] {
                    let key = ShaderCacheKeyShadowBlur {
                        msaa_sample_count,
                        max_shadow_casters,
                        radius,
                        reverse_z,
                    };
                    let label = format!("shadow blur {key:?}");
                    let src = ShaderTemplateShadowBlur::try_from(&key)
                        .and_then(|t| t.into_source())
                        .unwrap_or_else(|e| panic!("{label}: render failed: {e:?}"));
                    naga_validate(&src, &label);
                    // The taps go straight into the sums: gathered first into
                    // per-invocation arrays, each axis cost 0.6 ms instead of
                    // 0.27 at 1920x1435 on an M1 Max.
                    assert!(
                        !src.contains("var taps:") && !src.contains("var weights:"),
                        "{label}: the blur must not gather its taps into private arrays"
                    );
                }
            }
        }
    }
}

/// The light cull validates under both depth conventions, and its froxel pass
/// is one invocation per Z slice (the slice count's limit is asserted where
/// `DEFAULT_SLICE_COUNT` is defined).
#[test]
fn light_culling_shader_validates() {
    use crate::render_passes::light_culling::buffers::DEFAULT_SLICE_COUNT;
    use crate::render_passes::light_culling::shader::cache_key::ShaderCacheKeyLightCulling;
    use crate::render_passes::light_culling::shader::template::ShaderTemplateLightCulling;

    for reverse_z in [false, true] {
        let key = ShaderCacheKeyLightCulling {
            slice_count: DEFAULT_SLICE_COUNT,
            reverse_z,
        };
        let label = format!("light culling {key:?}");
        let src = ShaderTemplateLightCulling::try_from(&key)
            .and_then(|t| t.into_source())
            .unwrap_or_else(|e| panic!("{label}: render failed: {e:?}"));
        naga_validate(&src, &label);
        assert!(
            src.contains("@workgroup_size(SLICE_COUNT)\nfn cs_main("),
            "{label}: cs_main must run one invocation per Z slice"
        );
    }
}

/// The cull's spot cone test, mirrored on the CPU and brute-forced: whenever
/// the mirror drops a spot from a froxel, no point of that froxel may get a
/// non-zero `spot_falloff` from it. This is the claim the cull's lists rest on
/// (dropping a light must not change a pixel), checked for perspective and
/// orthographic froxels with the shading-side maths done in world space, as
/// the shaders do it.
///
/// The mirror follows `light_culling_wgsl/compute.wgsl` function for function
/// (`cone_column`, `cone_column_sphere`, `light_view_cone`,
/// `spot_cone_misses_sphere`, and the sub-sphere loop in `cs_main`); the
/// constants are read out of the shader source so they cannot drift.
#[test]
fn light_culling_spot_cone_test_is_conservative() {
    use crate::render_passes::light_culling::buffers::{DEFAULT_SLICE_COUNT, TILE_PIXEL_SIZE};
    use crate::render_passes::light_culling::shader::cache_key::ShaderCacheKeyLightCulling;
    use crate::render_passes::light_culling::shader::template::ShaderTemplateLightCulling;
    use glam::{Mat4, Vec2, Vec3, Vec3Swizzles, Vec4, Vec4Swizzles};

    let src = ShaderTemplateLightCulling::try_from(&ShaderCacheKeyLightCulling {
        slice_count: DEFAULT_SLICE_COUNT,
        reverse_z: false,
    })
    .and_then(|t| t.into_source())
    .unwrap();
    for needle in [
        "fn spot_cone_misses_sphere(",
        "fn cone_column(",
        "fn cone_column_sphere(",
        "fn light_view_cone(",
    ] {
        assert!(src.contains(needle), "cull shader lost `{needle}`");
    }
    let constant = |name: &str| -> f32 {
        let decl = format!("const {name}: ");
        let at = src
            .find(&decl)
            .unwrap_or_else(|| panic!("cull shader lost `{name}`"));
        let line = src[at..].lines().next().unwrap();
        let value = line.split('=').nth(1).unwrap().trim();
        value
            .trim_end_matches(';')
            .trim_end_matches('u')
            .parse()
            .unwrap_or_else(|e| panic!("{name}: `{value}`: {e}"))
    };
    let sub_spheres = constant("CONE_SUB_SPHERES") as u32;
    let tile_pad = constant("CONE_TILE_PAD_PIXELS");
    let pad_radius_scale = constant("CONE_PAD_RADIUS_SCALE");
    let pad_per_distance = constant("CONE_PAD_PER_DISTANCE");
    let pad_per_world_unit = constant("CONE_PAD_PER_WORLD_UNIT");
    let pad_abs = constant("CONE_PAD_ABS");
    let max_outer_cos = constant("CONE_MAX_OUTER_COS");

    // Deterministic uniform [0, 1).
    let mut state = 0x9E37_79B9_7F4A_7C15u64;
    let mut rnd = move || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        (state >> 40) as f32 / (1u64 << 24) as f32
    };

    let viewport = Vec2::new(1280.0, 720.0);
    let (z_near, z_far) = (0.1f32, 200.0f32);
    let log_far_over_near = (z_far / z_near).ln();
    let slices = DEFAULT_SLICE_COUNT;
    let tile = TILE_PIXEL_SIZE as f32;

    let mut culled = 0u32;
    let mut kept = 0u32;
    let mut lit_points = 0u32;
    for case in 0..6000u32 {
        let is_ortho = case % 4 == 3;
        let world_offset = if case % 5 == 0 {
            Vec3::new(900.0, -40.0, 1500.0)
        } else {
            Vec3::ZERO
        };
        let eye = world_offset + Vec3::new(rnd() - 0.5, rnd() * 0.5 + 0.2, rnd() - 0.5) * 12.0;
        let target = world_offset + Vec3::new(rnd() - 0.5, 0.0, rnd() - 0.5) * 4.0;
        let view = Mat4::look_at_rh(eye, target, Vec3::Y);
        let inv_view = view.inverse();
        let proj = if is_ortho {
            Mat4::orthographic_rh(-8.0, 8.0, -4.5, 4.5, z_near, z_far)
        } else {
            Mat4::perspective_rh(0.5 + rnd(), viewport.x / viewport.y, z_near, z_far)
        };
        let inv_proj = proj.inverse();
        // `ndc_to_view_pos` (forward-Z: the near plane is NDC z = 0).
        let ndc_to_view_pos = |ndc: Vec2| -> Vec3 {
            let v = inv_proj * Vec4::new(ndc.x, ndc.y, 0.0, 1.0);
            v.xyz() / v.w
        };

        // A spot somewhere around the scene.
        let apex = world_offset + Vec3::new(rnd() - 0.5, rnd() * 0.6, rnd() - 0.5) * 16.0;
        let dir = (Vec3::new(rnd() - 0.5, rnd() - 0.8, rnd() - 0.5)).normalize();
        let outer_angle = 0.05 + rnd() * 1.5;
        let inner_angle = outer_angle * rnd() * 0.95;
        let (inner_cos, outer_cos) = (inner_angle.cos(), outer_angle.cos());

        // `light_view_cone` + the candidate's view-space position.
        let apex_view = (view * apex.extend(1.0)).xyz();
        let dir_view = (view * dir.extend(0.0)).xyz();
        let testable = outer_cos > 0.0
            && outer_cos < max_outer_cos
            && inner_cos > outer_cos
            && dir.length_squared() > 0.25
            && dir_view.length_squared() > 1e-12;
        if !testable {
            continue;
        }
        let axis = dir_view * dir_view.length_squared().sqrt().recip();

        // A froxel (never the last slice; never slice 0 under ortho).
        let tiles = (viewport / tile).ceil();
        let tile_x = (rnd() * tiles.x).floor().min(tiles.x - 1.0);
        let tile_y = (rnd() * tiles.y).floor().min(tiles.y - 1.0);
        let z_slice = ((rnd() * (slices - 1) as f32) as u32).min(slices - 2);
        if is_ortho && z_slice == 0 {
            continue;
        }
        let z_lo = z_near * (log_far_over_near * z_slice as f32 / slices as f32).exp();
        let z_hi = z_near * (log_far_over_near * (z_slice + 1) as f32 / slices as f32).exp();

        // `cone_column`.
        let tile_px_min = Vec2::new(tile_x, tile_y) * tile;
        let tile_px_max = (tile_px_min + Vec2::splat(tile)).min(viewport);
        let px_min = tile_px_min - Vec2::splat(tile_pad);
        let px_max = tile_px_max + Vec2::splat(tile_pad);
        let ndc_x = [
            px_min.x / viewport.x * 2.0 - 1.0,
            px_max.x / viewport.x * 2.0 - 1.0,
        ];
        let ndc_y = [
            1.0 - px_max.y / viewport.y * 2.0,
            1.0 - px_min.y / viewport.y * 2.0,
        ];
        let (mut lo, mut hi) = (Vec2::splat(3.0e38), Vec2::splat(-3.0e38));
        for c in 0..4usize {
            let near_pos = ndc_to_view_pos(Vec2::new(ndc_x[c & 1], ndc_y[c >> 1]));
            let xy = if is_ortho {
                near_pos.xy()
            } else {
                near_pos.xy() / -near_pos.z
            };
            lo = lo.min(xy);
            hi = hi.max(xy);
        }
        let (base_lo, base_hi, slope_lo, slope_hi) = if is_ortho {
            (lo, hi, Vec2::ZERO, Vec2::ZERO)
        } else {
            (Vec2::ZERO, Vec2::ZERO, lo, hi)
        };

        // The sub-sphere loop of `cs_main`.
        let cone_z_lo = if z_slice == 0 { 0.0 } else { z_lo };
        let world_pad = pad_per_world_unit * eye.length() + pad_abs;
        let light_pad = pad_per_distance * apex_view.length();
        let sin_a = (1.0 - outer_cos * outer_cos).max(0.0).sqrt();
        let mut misses_all = true;
        for k in 0..sub_spheres {
            let n = sub_spheres as f32;
            let mix = |t: f32| cone_z_lo + (z_hi - cone_z_lo) * t;
            let z_a = mix((k as f32 - 0.01).max(0.0) / n);
            let z_b = mix((k as f32 + 1.01).min(n) / n);
            // `cone_column_sphere`.
            let xy_lo = base_lo + (slope_lo * z_a).min(slope_lo * z_b);
            let xy_hi = base_hi + (slope_hi * z_a).max(slope_hi * z_b);
            let (lo3, hi3) = (xy_lo.extend(-z_b), xy_hi.extend(-z_a));
            let center = (lo3 + hi3) * 0.5;
            let radius = (hi3 - lo3).length() * 0.5 * pad_radius_scale
                + pad_per_distance * center.length()
                + world_pad
                + light_pad;
            // `spot_cone_misses_sphere`.
            let v = center - apex_view;
            let along = v.dot(axis);
            let perp = (v - axis * along).length();
            let lateral = outer_cos * perp - sin_a * along;
            misses_all = misses_all && (lateral > radius || along < -radius);
        }

        // Points of the froxel as a consumer would see them: a pixel of the
        // tile (up to half a pixel off, as under TAA jitter), a depth of the
        // slice, unprojected to world space; then `light_sample`'s spot term.
        let mut any_lit = false;
        for i in 0..96u32 {
            // Corners and faces first, then the interior.
            let pick = |r: f32| if i < 32 { r.round() } else { r };
            let px = Vec2::new(
                tile_px_min.x + pick(rnd()) * (tile_px_max.x - tile_px_min.x),
                tile_px_min.y + pick(rnd()) * (tile_px_max.y - tile_px_min.y),
            ) + Vec2::new(rnd() - 0.5, rnd() - 0.5);
            let slice_lo = if z_slice == 0 && !is_ortho {
                0.02
            } else {
                z_lo
            };
            let z = slice_lo + pick(rnd()) * (z_hi - slice_lo);
            let ndc = Vec2::new(px.x / viewport.x * 2.0 - 1.0, 1.0 - px.y / viewport.y * 2.0);
            let near_pos = ndc_to_view_pos(ndc);
            let view_pos: Vec3 = if is_ortho {
                near_pos.xy().extend(-z)
            } else {
                near_pos * (z / -near_pos.z)
            };
            let world_pos = (inv_view * view_pos.extend(1.0)).xyz();

            let surface_to_light = apex - world_pos;
            let dist = surface_to_light.length();
            let light_dir = surface_to_light / dist.max(1e-6);
            let cos_l = light_dir.dot(-dir);
            let smoothed = ((cos_l - outer_cos) / (inner_cos - outer_cos)).clamp(0.0, 1.0);
            let falloff = smoothed * smoothed;
            if falloff != 0.0 {
                any_lit = true;
                assert!(
                    !misses_all,
                    "case {case}: spot culled from a froxel it lights \
                     (falloff {falloff} at {world_pos:?}; ortho {is_ortho}, tile \
                     ({tile_x}, {tile_y}), slice {z_slice}, apex {apex:?}, dir {dir:?}, \
                     outer {outer_angle})"
                );
            }
        }
        if misses_all {
            culled += 1;
        } else {
            kept += 1;
        }
        if any_lit {
            lit_points += 1;
        }
    }
    // Not vacuous: plenty of froxels on both sides, and the test must not
    // have degenerated into keeping everything.
    assert!(culled > 500, "only {culled} froxels culled");
    assert!(lit_points > 200, "only {lit_points} lit froxels sampled");
    assert!(kept >= lit_points);
}

/// The functions of `source` that `return` from inside a `switch`.
fn returns_inside_switch(source: &str) -> Vec<String> {
    // Comments and template tags are not code (and tags hold braces).
    let mut code = String::with_capacity(source.len());
    let mut rest = source;
    while !rest.is_empty() {
        let skip_to = [
            ("//", "\n"),
            ("/*", "*/"),
            ("{%", "%}"),
            ("{{", "}}"),
            ("{#", "#}"),
        ]
        .into_iter()
        .find(|(open, _)| rest.starts_with(open))
        .map(|(open, close)| match rest[open.len()..].find(close) {
            Some(at) => open.len() + at + close.len(),
            None => rest.len(),
        });
        match skip_to {
            Some(skip) => {
                code.push(' ');
                rest = &rest[skip..];
            }
            None => {
                let c = rest.chars().next().unwrap();
                code.push(c);
                rest = &rest[c.len_utf8()..];
            }
        }
    }

    let mut found = Vec::new();
    let (mut depth, mut function, mut switch_pending) = (0usize, String::new(), false);
    let mut switches: Vec<usize> = Vec::new();
    let mut word = String::new();
    let mut previous = String::new();
    for c in code.chars().chain([' ']) {
        if c.is_alphanumeric() || c == '_' {
            word.push(c);
            continue;
        }
        if !word.is_empty() {
            if previous == "fn" {
                function = word.clone();
            }
            switch_pending |= word == "switch";
            if word == "return" && !switches.is_empty() {
                found.push(function.clone());
            }
            previous = std::mem::take(&mut word);
        }
        if c == '{' {
            depth += 1;
            if std::mem::take(&mut switch_pending) {
                switches.push(depth);
            }
        } else if c == '}' {
            if switches.last() == Some(&depth) {
                switches.pop();
            }
            depth = depth.saturating_sub(1);
        }
    }
    found.dedup();
    found
}

/// single-exit-switch: no shader returns from inside a `switch`.
///
/// Measured on an M1 Max in Chrome 158: the transparent fragment shader, with
/// returns inside its texture-pool switches, took 0.77 ms on one full-screen
/// quad at 1 sample and 8.9 ms at 4. With the cases assigning and one return
/// after each switch it took 0.44 and 0.47. Why is not known (the compiler's
/// output was not inspected); this spelling is what was shown to trigger the
/// slowdown and to cure it, so every shader keeps to the cure.
#[test]
fn switches_have_a_single_exit() {
    let bad = "fn f(i: u32) -> u32 { switch i { case 0u: { return 1u; } default: {} } return 0u; }";
    assert_eq!(
        returns_inside_switch(bad),
        ["f"],
        "the check itself is broken"
    );

    fn scan(dir: &std::path::Path, failures: &mut Vec<String>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                scan(&path, failures);
            } else if path.extension().is_some_and(|e| e == "wgsl") {
                let source = std::fs::read_to_string(&path).unwrap();
                for function in returns_inside_switch(&source) {
                    failures.push(format!("{}: fn {function}", path.display()));
                }
            }
        }
    }
    let crates = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut failures = Vec::new();
    scan(&crates.join("src"), &mut failures);
    // A published crate has no sibling to scan.
    let materials = crates.join("../materials/src");
    if materials.is_dir() {
        scan(&materials, &mut failures);
    }
    assert!(
        failures.is_empty(),
        "return inside a switch (assign and return after it instead):\n{}",
        failures.join("\n")
    );
}

/// Extracts `fn <name>(...) { ... }` (signature through the matching closing
/// brace) from rendered WGSL.
fn wgsl_function<'a>(src: &'a str, name: &str) -> &'a str {
    let start = src
        .find(&format!("fn {name}("))
        .unwrap_or_else(|| panic!("fn {name} not found"));
    let open = start + src[start..].find('{').expect("fn body");
    let mut depth = 0usize;
    for (i, c) in src[open..].char_indices() {
        match c {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    return &src[start..open + i + 1];
                }
            }
            _ => {}
        }
    }
    panic!("fn {name}: unbalanced braces")
}

/// TAA (plan 04, phase 1): every geometry-family variant with the motion
/// vector target renders and validates — plain (3 shapes), masked,
/// custom-vertex (plain + instanced) and masked + custom-vertex.
#[test]
fn taa_geometry_variants_validate() {
    use crate::render_passes::geometry::shader::variant_tests::rendered_variants;
    let variants = rendered_variants(None, true);
    assert_eq!(variants.len(), 8, "the variant list itself changed");
    for (label, src) in variants {
        let label = format!("TAA {label}");
        naga_validate(&src, &label);
        assert!(
            src.contains("fn apply_vertex_prev("),
            "{label}: no previous evaluation"
        );
        assert!(
            src.contains("velocity: vec2<f32>"),
            "{label}: no velocity output"
        );
    }
}

/// TAA's texture LOD bias (03 §7) is in every TAA geometry variant on BOTH
/// velocity paths: with the motion-vector target (geometry path) and without
/// it (the prep-pass fallback, `GeometryTargets::TaaPrep`). TAA-off variants
/// never scale the derivatives. And the fallback key is the one that gets it.
#[test]
fn taa_mip_bias_is_in_every_taa_geometry_variant() {
    use crate::anti_alias::AntiAliasing;
    use crate::render_passes::geometry::pipeline::GeometryTargets;
    use crate::render_passes::geometry::shader::variant_tests::rendered_variants_with;
    const SCALE: &str = "exp2(camera_raw.prev_position.w)";
    for (velocity, mip_bias) in [(true, true), (false, true), (false, false)] {
        for (label, src) in rendered_variants_with(None, velocity, mip_bias) {
            let label = format!("{label} velocity={velocity} mip_bias={mip_bias}");
            naga_validate(&src, &label);
            assert_eq!(src.contains(SCALE), mip_bias, "{label}");
            assert_eq!(src.contains("out.velocity"), velocity, "{label}");
        }
    }
    let taa = AntiAliasing::taa(crate::taa::TaaConfig::native());
    let geometry_path = crate::render_textures::RenderTextureFormats::defaults();
    let mut fallback_path = crate::render_textures::RenderTextureFormats::defaults();
    fallback_path.prep_velocity_path = true;
    let targets = GeometryTargets::from_aa(&taa, &fallback_path);
    assert_eq!(targets, GeometryTargets::TaaPrep);
    assert!(targets.mip_bias() && !targets.velocity());
    assert_eq!(targets.msaa_samples(), None);
    let geometry = GeometryTargets::from_aa(&taa, &geometry_path);
    assert!(geometry.mip_bias() && geometry.velocity());
    for off in [
        AntiAliasing::none(),
        AntiAliasing::msaa4(),
        AntiAliasing::smaa(),
    ] {
        // The renderer's path flag is irrelevant without TAA.
        assert!(!GeometryTargets::from_aa(&off, &geometry_path).mip_bias());
        assert!(!GeometryTargets::from_aa(&off, &fallback_path).mip_bias());
    }
}

/// TAA zero-cost-off: no geometry variant without TAA carries any of its code
/// (the rendered sources are also byte-identical to the pre-TAA tree; that was
/// checked when the variant landed, this keeps the identifiers out).
#[test]
fn taa_off_geometry_variants_have_no_taa_code() {
    use crate::render_passes::geometry::shader::variant_tests::rendered_variants;
    for msaa in [None, Some(4)] {
        for (label, src) in rendered_variants(msaa, false) {
            // (`prev_view_proj` / `prev_position` are camera fields every
            // shader declares; these are the geometry variant's own.)
            for ident in [
                "prev_state",
                "prev_morph_weight",
                "prev_skin_joint_matrix",
                "prev_instance_transform",
                "_prev(",
                "velocity",
                "clip_now",
                "clip_prev",
                "taa_motion_vector",
                "apply_vertex_prev",
            ] {
                assert!(
                    !src.contains(ident),
                    "{label} msaa={msaa:?}: TAA-off source contains `{ident}`"
                );
            }
        }
    }
}

/// TAA motion vectors are divided PER FRAGMENT (03 §2.2): the vertex stage
/// outputs the clip positions and the fragment divides. Dividing in the vertex
/// stage and interpolating NDC is wrong under perspective, so pin the
/// spelling: the divide lives in `taa_motion_vector`, the fragment calls it
/// with the interpolated clip varyings, and the vertex stage never divides
/// them.
#[test]
fn taa_motion_vector_divides_per_fragment() {
    use crate::render_passes::geometry::shader::variant_tests::rendered_variants;
    for (label, src) in rendered_variants(None, true) {
        let divide = wgsl_function(&src, "taa_motion_vector");
        assert!(
            divide.contains("clip_now.xy / clip_now.w")
                && divide.contains("clip_prev.xy / clip_prev.w"),
            "{label}: the per-fragment divide moved:\n{divide}"
        );
        let fragment = wgsl_function(&src, "fs_main");
        assert!(
            fragment.contains("taa_motion_vector(input.clip_now, input.clip_prev)"),
            "{label}: the fragment no longer divides the interpolated clip positions"
        );
        let vertex = wgsl_function(&src, "vert_main");
        assert!(
            vertex.contains("out.clip_now = camera.view_proj_unjittered *")
                && vertex.contains("out.clip_prev = camera.prev_view_proj *"),
            "{label}: the vertex stage must output UNJITTERED clip positions"
        );
        for bad in [
            "clip_now.xy /",
            "clip_prev.xy /",
            "clip_now.w",
            "clip_prev.w",
        ] {
            assert!(
                !vertex.contains(bad),
                "{label}: the vertex stage divides the motion clip positions (`{bad}`)"
            );
        }
    }
}

/// The previous-frame evaluation (`motion_prev.wgsl`) copies the current
/// morph / skin functions with only the buffer swapped. Pin that they stay
/// copies: any change to the current ones must be mirrored, or the vectors of
/// morphed / skinned meshes go wrong silently.
#[test]
fn taa_prev_functions_mirror_current() {
    use crate::render_passes::geometry::shader::variant_tests::rendered_variants;
    // The custom-vertex variant has every function (normal / tangent morphs
    // are only emitted for the hook).
    let (_, src) = rendered_variants(None, true)
        .into_iter()
        .find(|(label, _)| label == "custom-vertex inst=false")
        .expect("custom-vertex variant");
    // `buffer[X]` -> `accessor(X)` (no nested brackets in these reads).
    fn swap_reads(src: &str, buffer: &str, accessor: &str) -> String {
        let mut out = String::new();
        let mut rest = src;
        while let Some(at) = rest.find(buffer) {
            let before = &rest[..at];
            // Only whole identifiers (`skin_joint_matrices`, not a suffix).
            let whole = before
                .chars()
                .last()
                .is_none_or(|c| !(c.is_alphanumeric() || c == '_'));
            let after = &rest[at + buffer.len()..];
            if whole && after.starts_with('[') {
                let close = after.find(']').expect("closing bracket");
                out.push_str(before);
                out.push_str(&format!("{accessor}({})", &after[1..close]));
                rest = &after[close + 1..];
            } else {
                out.push_str(&rest[..at + buffer.len()]);
                rest = after;
            }
        }
        out.push_str(rest);
        out
    }
    for (current, prev, buffer, accessor) in [
        (
            "apply_position_morphs",
            "apply_position_morphs_prev",
            "geometry_morph_weights",
            "prev_morph_weight",
        ),
        (
            "apply_normal_morphs",
            "apply_normal_morphs_prev",
            "geometry_morph_weights",
            "prev_morph_weight",
        ),
        (
            "apply_tangent_morphs",
            "apply_tangent_morphs_prev",
            "geometry_morph_weights",
            "prev_morph_weight",
        ),
        (
            "apply_position_skin",
            "apply_position_skin_prev",
            "skin_joint_matrices",
            "prev_skin_joint_matrix",
        ),
    ] {
        let expected = swap_reads(
            &wgsl_function(&src, current).replacen(
                &format!("fn {current}("),
                &format!("fn {prev}("),
                1,
            ),
            buffer,
            accessor,
        );
        assert_eq!(
            wgsl_function(&src, prev),
            expected,
            "{prev} no longer mirrors {current}"
        );
    }
}

/// Every TAA fallback velocity-overlay variant, rendered: the three plain
/// draw shapes and a vertex-hook material, each in the shipping and the debug
/// check variant. `(label, key, wgsl)`.
pub(crate) fn taa_overlay_variants() -> Vec<(
    String,
    crate::render_passes::taa_overlay::shader::cache_key::ShaderCacheKeyTaaOverlay,
    String,
)> {
    use crate::render_passes::taa_overlay::shader::{
        cache_key::{ShaderCacheKeyTaaOverlay, TaaOverlayCustomVertex},
        template::ShaderTemplateTaaOverlay,
    };
    let hook = TaaOverlayCustomVertex {
        shader_id: MaterialShaderId::PBR,
        dynamic_vertex: crate::render_passes::geometry::shader::variant_tests::dynamic_vertex(),
        texture_pool_arrays_len: 2,
        texture_pool_samplers_len: 2,
    };
    let mut out = Vec::new();
    for debug in [false, true] {
        for (instancing, storage, custom) in [
            (false, true, None),
            (false, false, None),
            (true, false, None),
            (false, false, Some(hook.clone())),
        ] {
            let is_hook = custom.is_some();
            let key = ShaderCacheKeyTaaOverlay {
                instancing_transforms: instancing,
                meta_storage_array: storage,
                custom_vertex: custom,
                debug,
                reverse_z: true,
            };
            let src = ShaderTemplateTaaOverlay::try_from(&key)
                .unwrap()
                .into_source()
                .unwrap();
            out.push((
                format!("overlay inst={instancing} storage={storage} hook={is_hook} debug={debug}"),
                key,
                src,
            ));
        }
    }
    out
}

/// TAA fallback velocity overlay (docs/TAA.md §3.10): every variant
/// validates; its vertex stage is the geometry pass's TAA vertex stage
/// verbatim (two evaluations, unjittered clip positions on both ends); the
/// fragment divides per fragment and stores ONLY under the identity test.
#[test]
fn taa_overlay_variants_validate() {
    use crate::render_passes::geometry::shader::{
        cache_key::ShaderCacheKeyGeometry, template::ShaderTemplateGeometryVertex,
    };
    use askama::Template;
    for (label, key, src) in taa_overlay_variants() {
        naga_validate(&src, &label);
        // The vertex stage: the geometry velocity variant's, byte for byte.
        let vertex = ShaderTemplateGeometryVertex::new(&ShaderCacheKeyGeometry {
            instancing_transforms: key.instancing_transforms,
            meta_storage_array: key.meta_storage_array,
            msaa_samples: None,
            velocity: true,
            mip_bias: false,
            dynamic_vertex_shader: key.custom_vertex.as_ref().map(|c| c.dynamic_vertex.clone()),
        })
        .render()
        .unwrap();
        assert!(
            src.contains(&vertex),
            "{label}: vertex stage differs from the geometry pass's"
        );
        let vert = wgsl_function(&src, "vert_main");
        assert!(
            vert.contains("out.clip_now = camera.view_proj_unjittered *")
                && vert.contains("out.clip_prev = camera.prev_view_proj *")
                && src.contains("fn apply_vertex_prev("),
            "{label}: no unjittered current + previous evaluation"
        );
        let frag = wgsl_function(&src, "fs_main");
        let store = frag.find("textureStore(").expect("store");
        let identity = frag.find("if (same)").expect("identity test");
        assert!(identity < store, "{label}: store outside the identity test");
        assert_eq!(frag.matches("textureStore(").count(), 1, "{label}");
        assert!(
            frag.contains("all(vis == ids) && all(bary.zw == split16(input.instance_id))"),
            "{label}: the identity test changed"
        );
        assert!(
            frag.contains("taa_motion_vector(input.clip_now, input.clip_prev)"),
            "{label}: the fragment no longer divides the interpolated clip positions"
        );
        assert_eq!(src.contains("taa_overlay_check"), key.debug, "{label}");
    }
}

/// The storage buffers each overlay variant binds (all of them visible to
/// the vertex stage, which is where the device limit bites; the debug
/// counters are fragment-only and read-write) match the constants behind the
/// capability tiers, and the tiers follow the limit.
#[test]
fn taa_overlay_storage_buffers_fit_the_tiers() {
    use crate::anti_alias::{
        TaaFallbackOverlay, TAA_OVERLAY_CUSTOM_VERTEX_STORAGE_BUFFERS, TAA_OVERLAY_STORAGE_BUFFERS,
    };
    let mut plain_max = 0;
    let mut hook_max = 0;
    for (label, key, src) in taa_overlay_variants() {
        let read_only = src.matches("var<storage, read>").count() as u32;
        if key.custom_vertex.is_some() {
            hook_max = hook_max.max(read_only);
        } else {
            plain_max = plain_max.max(read_only);
        }
        assert!(
            !src.contains("var<storage, read_write>") || label.contains("debug=true"),
            "{label}: a writable storage buffer outside the debug check"
        );
    }
    assert_eq!(plain_max, TAA_OVERLAY_STORAGE_BUFFERS);
    assert_eq!(hook_max, TAA_OVERLAY_CUSTOM_VERTEX_STORAGE_BUFFERS);
    for (limit, tier) in [
        (4, TaaFallbackOverlay::Off),
        (5, TaaFallbackOverlay::Off),
        (6, TaaFallbackOverlay::NoVertexHooks),
        // The WebGPU default.
        (8, TaaFallbackOverlay::NoVertexHooks),
        (9, TaaFallbackOverlay::NoVertexHooks),
        (10, TaaFallbackOverlay::All),
        (16, TaaFallbackOverlay::All),
    ] {
        assert_eq!(
            TaaFallbackOverlay::for_storage_buffer_limit(limit),
            tier,
            "limit {limit}"
        );
    }
}

#[test]
fn taa_resolve_shader_validates() {
    // The TAA resolve must naga-validate for every variant (reverse_z ×
    // reactive). Beyond validity, pin what keeps it from ghosting (01 G2-G7,
    // 03 §4) and the Apple GPU rules it was written to (02).
    use crate::post_process::ToneMapping;
    use crate::render_passes::taa::shader::{
        cache_key::ShaderCacheKeyTaa, template::ShaderTemplateTaa,
    };
    for (reverse_z, reactive, tonemapping, debug_views) in [false, true].into_iter().flat_map(|z| {
        [false, true].into_iter().flat_map(move |r| {
            [
                ToneMapping::None,
                ToneMapping::KhronosNeutralPbr,
                ToneMapping::Aces,
            ]
            .into_iter()
            .flat_map(move |t| [false, true].into_iter().map(move |d| (z, r, t, d)))
        })
    }) {
        for disocclusion in [
            crate::taa::TaaDisocclusion::Depth,
            crate::taa::TaaDisocclusion::DepthAndMotion,
            crate::taa::TaaDisocclusion::DepthMotionAndId,
        ] {
            {
                let label = format!(
                "taa resolve reverse_z={reverse_z} reactive={reactive} tonemapping={tonemapping:?} debug_views={debug_views} disocclusion={disocclusion:?}"
            );
                let src = ShaderTemplateTaa::try_from(&ShaderCacheKeyTaa {
                    reverse_z,
                    reactive,
                    tonemapping,
                    debug_views,
                    disocclusion,
                })
                .unwrap_or_else(|e| panic!("{label}: template build failed: {e:?}"))
                .into_source()
                .unwrap_or_else(|e| panic!("{label}: render failed: {e:?}"));
                naga_validate(&src, &label);
                assert!(
                    src.contains("fn cs_main("),
                    "{label}: resolve module missing `fn cs_main` entry point"
                );
                // Zero cost per disocclusion level: a level that is off has none
                // of its bindings, reads or code.
                let motion = disocclusion.motion();
                let id = disocclusion.id();
                for (needle, want) in [
                    ("var prev_velocity_tex", motion),
                    ("textureLoad(prev_velocity_tex", motion),
                    ("var visibility_tex", id),
                    ("var prev_visibility_tex", id),
                    ("tile_id", id),
                    ("fn mesh_id(", id),
                    // `TaaTuning::edge_release`: only the id level reads it,
                    // behind a uniform branch (off by default).
                    ("if (params.edge_release > 0.0)", id),
                    ("alpha = max(alpha, params.edge_release);", id),
                ] {
                    assert_eq!(
                        src.contains(needle),
                        want,
                        "{label}: `{needle}` present must be {want}"
                    );
                }

                // G5 — the variance clip (03 §4.6), comment-pinned in the wgsl:
                // a mean ± γσ box in YCoCg of the TONEMAPPED current 3×3, the
                // history CLIPPED along the line to the mean (not clamped per
                // channel), and the clipped history is what gets blended.
                for line in [
                "let mean = m1 / kept;",
                // Taps outside the image (clamped to the edge sample) take no
                // part in the box or the reconstruction.
                "kept += keep * inside;",
                "let w = w0.x * w0.y * keep * inside;",
                "let sigma = sqrt(max(m2 / kept - mean * mean, vec3<f32>(0.0)));",
                "let box_extent = max(gamma * sigma, vec3<f32>(max(1.5e-3, quant)));",
                "let clip_scale = max(max(over.x, max(over.y, over.z)), 1.0);",
                "let history_clipped = max(ycocg_to_rgb(mean + to_history / clip_scale), vec3<f32>(0.0));",
                "var result = mix(history_clipped, current, alpha);",
            ] {
                assert!(src.contains(line), "{label}: variance clip must contain `{line}`");
            }
                // Unconditional: every statement of the clip sits at the top
                // level of cs_main (4-space indent), never inside a branch that
                // could skip it ("no skip-the-clip-when-still shortcut").
                for line in [
                    "    let history_y = rgb_to_ycocg(history_rgb);",
                    "    let over = abs(to_history) / box_extent;",
                    "    let history_clipped = max(",
                    "    var result = mix(history_clipped, current, alpha);",
                ] {
                    assert!(
                        src.lines().any(|l| l.starts_with(line)),
                        "{label}: `{}` must be an unconditional top-level statement",
                        line.trim()
                    );
                }
                assert!(
                    !src.contains("clamp(history_y") && !src.contains("clamp(history_rgb, nb_"),
                    "{label}: history must be clipped towards the mean, not clamped per channel"
                );
                // G11 — the box and the blend live in the working space (what
                // the display shows): the current 3×3 and the history are moved
                // there before the moments, the clip and the blend.
                assert!(
                    src.contains("let c = to_work(sanitize(textureLoad(color_tex, p, 0).rgb));")
                        && src.contains(
                            "tile[i] = vec4<f32>(rgb_to_ycocg(c), textureLoad(depth_tex, p, 0));"
                        ),
                    "{label}: the current 3×3 must be in the working space before the moments"
                );
                assert!(
                    src.contains(
                        "let history_rgb = to_work(untonemap(sample_history(uv_hist, O)));"
                    ),
                    "{label}: the history must be in the working space before the clip"
                );
                // The working space is the display's own curve for this
                // tonemapper.
                let curve = match tonemapping {
                    ToneMapping::KhronosNeutralPbr => {
                        "let new_peak = 1.0 - KN_D * KN_D / (peak + KN_D - KN_START);"
                    }
                    ToneMapping::Aces => {
                        "return x * (ACES_A * x + ACES_B) / (x * (ACES_C * x + ACES_D) + ACES_E);"
                    }
                    ToneMapping::None => "return tonemap(c);",
                };
                assert!(
                    src.contains(curve),
                    "{label}: working space is not the display curve"
                );
                // The debug views exist only in their variant (their branch costs
                // the production resolve ~0.12 ms even when never taken).
                assert_eq!(
                    src.contains("params.debug_view"),
                    debug_views,
                    "{label}: debug views must be compiled exactly in the debug variant"
                );
                // G2 — jitter removed where the current frame is sampled.
                assert!(
                    src.contains("let dxy1 = vec2<f32>(p0) + 0.5 - jitter - r_pos;"),
                    "{label}: reconstruction must place each sample at p + 0.5 - j"
                );
                // The 3x3 comes from a workgroup tile: an array in WORKGROUP
                // memory (allowed), filled before a barrier that every invocation
                // reaches (the out-of-image return comes after it).
                assert!(
                    src.contains("var<workgroup> tile: array<vec4<f32>, 100>;"),
                    "{label}: shared tile"
                );
                let barrier = src.find("workgroupBarrier();").expect("barrier");
                let bounds = src
                    .find("if (q.x >= post_dims.x || q.y >= post_dims.y) {")
                    .expect("bounds check");
                assert!(
                    barrier < bounds,
                    "{label}: the bounds-check return must follow the barrier"
                );
                // G4 — Catmull-Rom history (5 bilinear taps), never plain bilinear.
                assert_eq!(
                    src.matches("textureSampleLevel(history_prev_tex").count(),
                    5,
                    "{label}: history fetch must be the 5-tap Catmull-Rom"
                );
                // G6 / G3 — depth convention picks the nearer sample.
                let nearer = if reverse_z {
                    "return a > b;"
                } else {
                    "return a < b;"
                };
                assert!(src.contains(nearer), "{label}: nearer() must be `{nearer}`");
                let sky = if reverse_z {
                    "depth <= 0.0"
                } else {
                    "depth >= 1.0"
                };
                assert!(src.contains(sky), "{label}: sky test must be `{sky}`");
                // The reactive axis really is structural.
                assert_eq!(
                    src.contains("var reactive_tex"),
                    reactive,
                    "{label}: reactive binding must exist exactly in the reactive variant"
                );
                // Single-sample depth (MSAA is off under TAA).
                assert!(
                    !src.contains("texture_depth_multisampled_2d"),
                    "{label}: resolve must not bind multisampled depth"
                );

                // Apple GPU rules (02): no `switch` at all (a `return` inside one
                // cost 19x on one quad), no loops (the 3×3 is unrolled at
                // template time), and no per-invocation array in any function.
                // Comments mention the rules by name, so check the code only.
                let code: String = src
                    .lines()
                    .map(|l| l.split("//").next().unwrap_or(""))
                    .collect::<Vec<_>>()
                    .join("\n");
                assert!(
                    !code.contains("switch"),
                    "{label}: no `switch` in the resolve"
                );
                for kw in ["for (", "for(", "loop {", "while ("] {
                    assert!(
                    !code.contains(kw),
                    "{label}: the resolve must be loop-free (found `{kw}`); unroll at template time"
                );
                }
                assert_eq!(
                    src.matches("// One tap of the unrolled 3x3").count(),
                    9,
                    "{label}: the 3×3 neighbourhood must be unrolled into 9 blocks"
                );
                let module = naga::front::wgsl::parse_str(&src).expect("validated above");
                let functions = module
                    .functions
                    .iter()
                    .map(|(_, f)| f)
                    .chain(module.entry_points.iter().map(|ep| &ep.function));
                for function in functions {
                    let name = function.name.as_deref().unwrap_or("?");
                    for (_, local) in function.local_variables.iter() {
                        assert!(
                            !matches!(module.types[local.ty].inner, naga::TypeInner::Array { .. }),
                            "{label}: fn {name} declares a per-invocation array `{}`",
                            local.name.as_deref().unwrap_or("?")
                        );
                    }
                    for (_, expr) in function.expressions.iter() {
                        if let naga::Expression::Compose { ty, .. } = expr {
                            assert!(
                                !matches!(module.types[*ty].inner, naga::TypeInner::Array { .. }),
                                "{label}: fn {name} builds an array value"
                            );
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn taa_rgba16float_stores_are_rounded() {
    // Every colour the TAA passes store into an rgba16float texture goes
    // through `taa_round_f16` first: a compute-shader store truncates on Apple
    // GPUs, and the history is stored again every frame, so the loss
    // accumulated into a converged image one 8-bit level too dark on 7-16% of
    // a flat-shaded scene's pixels (docs/TAA.md §7).
    use crate::render_passes::taa::rcas::RCAS_SHADER_SOURCE;
    use crate::render_passes::taa::shader::{
        cache_key::ShaderCacheKeyTaa, template::ShaderTemplateTaa,
    };
    let shared = include_str!("render_passes/shared/shared_wgsl/taa/f16_round.wgsl");
    let body = |src: &str| -> String {
        let start = src
            .find("fn taa_round_f16(")
            .expect("taa_round_f16 must be defined");
        let end = start + src[start..].find("\n}").expect("function end") + 2;
        src[start..end].to_string()
    };
    for (reactive, debug_views) in [(false, false), (true, false), (false, true), (true, true)] {
        let src = ShaderTemplateTaa::try_from(&ShaderCacheKeyTaa {
            reverse_z: true,
            reactive,
            tonemapping: crate::post_process::ToneMapping::KhronosNeutralPbr,
            debug_views,
            disocclusion: crate::taa::TaaDisocclusion::default(),
        })
        .unwrap()
        .into_source()
        .unwrap();
        let stores: Vec<&str> = src
            .lines()
            .filter(|l| l.contains("textureStore("))
            .collect();
        assert_eq!(stores.len(), 2, "resolve: history and output stores");
        for line in stores {
            assert!(
                line.contains("taa_round_f16("),
                "resolve: unrounded rgba16float store `{}`",
                line.trim()
            );
        }
        assert_eq!(body(&src), body(shared));
    }
    // RCAS: the sharpened store is rounded; the HUD pass-through store copies
    // a texel that is already a binary16 value.
    let stores: Vec<&str> = RCAS_SHADER_SOURCE
        .lines()
        .filter(|l| l.contains("textureStore("))
        .collect();
    assert_eq!(stores.len(), 2, "rcas: pass-through and sharpened stores");
    assert!(stores[0].contains("textureLoad(src_tex, p, 0)"));
    assert!(stores[1].contains("taa_round_f16(out)"));
    // rcas.wgsl is not a template, so it carries a copy: keep it identical.
    assert_eq!(body(RCAS_SHADER_SOURCE), body(shared));

    // The bit trick itself, mirrored: the nearest binary16 value (10 mantissa
    // bits), ties up, for every value from the smallest normal half upwards.
    fn round_f16(x: f32) -> f32 {
        f32::from_bits((x.max(0.0).to_bits() + 0x1000) & 0xFFFF_E000)
    }
    let mut x = 6.2e-5f64;
    while x < 60000.0 {
        let e = x.log2().floor();
        let ulp = 2f64.powf(e - 10.0);
        let expected = ((x / ulp) + 0.5).floor() * ulp;
        let got = round_f16(x as f32) as f64;
        // `x as f32` rounds x first; allow that rounding to move a tie.
        assert!(
            (got - expected).abs() <= ulp * 1.0e-3 || ((x / ulp).fract() - 0.5).abs() < 1.0e-4,
            "round_f16({x}) = {got}, expected {expected}"
        );
        assert_eq!(round_f16(got as f32) as f64, got, "idempotent");
        assert!((got - x).abs() <= ulp * 0.5 * 1.001);
        x *= 1.000_37;
    }
    assert_eq!(round_f16(0.0), 0.0);
    assert_eq!(round_f16(-1.0), 0.0);
    assert_eq!(round_f16(f32::INFINITY), f32::INFINITY);
    // The largest value below 1 the history may hold stays below 1.
    assert!(round_f16(0.9995) < 1.0);
}

#[test]
fn taa_working_space_curves_invert() {
    // The resolve averages in the display's working space and converts back
    // every frame (history stored in Karis(HDR)), so the inverse must undo
    // the curve closely, or the history drifts a little every frame. CPU
    // mirrors of `display_curve` / `display_curve_inverse` in resolve.wgsl;
    // the WGSL is pinned to the same formulas by
    // `taa_resolve_shader_validates`.
    fn max3(c: [f32; 3]) -> f32 {
        c[0].max(c[1]).max(c[2])
    }
    fn min3(c: [f32; 3]) -> f32 {
        c[0].min(c[1]).min(c[2])
    }
    const S: f32 = 0.76;
    const D: f32 = 0.24;
    const DS: f32 = 0.15;
    fn kn(c: [f32; 3]) -> [f32; 3] {
        let x = min3(c);
        let offset = if x < 0.08 { x - 6.25 * x * x } else { 0.04 };
        let r = c.map(|v| v - offset);
        let peak = max3(r);
        if peak < S {
            return r;
        }
        let np = 1.0 - D * D / (peak + D - S);
        let g = 1.0 - 1.0 / (DS * (peak - np) + 1.0);
        r.map(|v| v * (np / peak) * (1.0 - g) + np * g)
    }
    fn kn_inv(y: [f32; 3]) -> [f32; 3] {
        let y = y.map(|v| v.max(0.0));
        let np = max3(y).clamp(S, 0.999_999_9);
        let peak = D * D / (1.0 - np) - D + S;
        let g = 1.0 - 1.0 / (DS * (peak - np) + 1.0);
        let c = if max3(y) < S {
            y
        } else {
            y.map(|v| (v - g * np) / (1.0 - g) * (peak / np.max(1e-6)))
        };
        let m = min3(c).max(0.0);
        let offset = if m < 0.04 {
            (m / 6.25).sqrt() - m
        } else {
            0.04
        };
        c.map(|v| (v + offset).max(0.0))
    }
    const A: f32 = 2.51;
    const B: f32 = 0.03;
    const C: f32 = 2.43;
    const DD: f32 = 0.59;
    const E: f32 = 0.14;
    fn aces(x: [f32; 3]) -> [f32; 3] {
        x.map(|x| x * (A * x + B) / (x * (C * x + DD) + E))
    }
    fn aces_inv(y: [f32; 3]) -> [f32; 3] {
        y.map(|y| {
            let y = y.clamp(0.0, A / C - 1e-4);
            let qa = A - C * y;
            let qb = B - DD * y;
            let root = (qb * qb + 4.0 * qa * E * y).sqrt();
            if qb > 0.0 {
                2.0 * E * y / (qb + root).max(1e-12)
            } else {
                (root - qb) / (2.0 * qa)
            }
        })
    }
    // What matters is what the display shows: the curve of the round trip
    // against the curve of the colour (a strongly compressed, saturated
    // highlight's weakest channel is poorly conditioned in HDR but invisible
    // after the curve). Below the knee the round trip is exact in HDR too.
    let mut worst = (0.0f32, 0.0f32, 0.0f32);
    for i in 0..2000 {
        let t = i as f32 / 2000.0;
        for c in [
            [t * 0.1, t * 0.1, t * 0.1],
            [t * 3.0, t * 1.0, t * 0.2],
            [t * 40.0, t * 30.0, t * 35.0],
            [0.01, t * 8.0, 0.5 * t],
            [t * 0.7, t * 0.3, t * 0.05],
        ] {
            let (k1, a1) = (kn(kn_inv(kn(c))), kn(c));
            let (k2, a2) = (aces(aces_inv(aces(c))), aces(c));
            for k in 0..3 {
                worst.0 = worst.0.max((k1[k] - a1[k]).abs());
                worst.1 = worst.1.max((k2[k] - a2[k]).abs());
            }
            if max3(c) < 0.7 {
                let back = kn_inv(kn(c));
                for k in 0..3 {
                    worst.2 = worst.2.max((back[k] - c[k]).abs());
                }
            }
        }
    }
    // A thousandth of an 8-bit display level.
    assert!(
        worst.0 < 4e-6,
        "Khronos neutral round trip, display space: {}",
        worst.0
    );
    assert!(
        worst.1 < 4e-6,
        "ACES round trip, display space: {}",
        worst.1
    );
    assert!(
        worst.2 < 1e-5,
        "Khronos neutral below the knee, HDR: {}",
        worst.2
    );
}

/// Ports of the G-buffer's normal / tangent encoding in `shared_wgsl/math.wgsl`,
/// with the target's half-float rounding: every direction comes back, the ones
/// along an axis and close to -Z included. The `normals-survive-the-gbuffer`
/// player test runs the shader itself.
#[test]
fn normals_and_tangents_survive_the_gbuffer() {
    use glam::{Vec2, Vec3, Vec3Swizzles};
    use std::f32::consts::{PI, TAU};

    fn half(x: f32) -> f32 {
        let x = half::f16::from_f32(x).to_f32();
        if x < half::f16::MIN_POSITIVE.to_f32() {
            0.0
        } else {
            x
        }
    }
    fn sign_not_zero(v: Vec2) -> Vec2 {
        Vec2::select(v.cmpge(Vec2::ZERO), Vec2::ONE, Vec2::NEG_ONE)
    }
    fn encode(n: Vec3) -> Vec2 {
        let n = n / (n.x.abs() + n.y.abs() + n.z.abs());
        let xy = if n.z < 0.0 {
            (Vec2::ONE - n.yx().abs()) * sign_not_zero(n.xy())
        } else {
            n.xy()
        };
        xy * 0.5 + Vec2::splat(0.5)
    }
    fn decode(e: Vec2) -> Vec3 {
        let f = e * 2.0 - Vec2::ONE;
        let z = 1.0 - f.x.abs() - f.y.abs();
        let t = (-z).clamp(0.0, 1.0);
        (f - sign_not_zero(f) * t).extend(z).normalize()
    }
    fn canonical_tb(n: Vec3) -> (Vec3, Vec3) {
        let d = n.xy().dot(n.xy());
        if n.z < 0.0 && d < 1e-20 {
            return (Vec3::NEG_Y, Vec3::NEG_X);
        }
        let a = if n.z < 0.0 {
            (1.0 - n.z) / d
        } else {
            1.0 / (1.0 + n.z)
        };
        let bb = -n.x * n.y * a;
        (
            Vec3::new(1.0 - n.x * n.x * a, bb, -n.x),
            Vec3::new(bb, 1.0 - n.y * n.y * a, -n.y),
        )
    }
    // Normal and tangent, packed, stored and unpacked.
    fn round_trip(normal: Vec3, tangent: Vec3) -> (Vec3, Vec3) {
        let e = encode(normal);
        let stored = Vec2::new(half(e.x), half(e.y));
        let (t, b) = canonical_tb(decode(stored));
        let angle = half((tangent.dot(b).atan2(tangent.dot(t)) + PI) / TAU);

        let n = decode(stored);
        let (t, b) = canonical_tb(n);
        let theta = angle * TAU - PI;
        (n, (theta.cos() * t + theta.sin() * b).normalize())
    }

    let mut directions = vec![
        // A half turn about Y in f32: x is almost, not exactly, 0.
        Vec3::new(8.7e-8, 0.0, -1.0),
        Vec3::new(-0.0, -0.0, -1.0),
    ];
    // Axes, and the planes between them.
    for x in [-1.0, -0.6, 0.0, 0.6, 1.0] {
        for y in [-1.0, -0.6, 0.0, 0.6, 1.0] {
            for z in [-1.0, -0.8, 0.0, 0.8, 1.0] {
                directions.push(Vec3::new(x, y, z));
            }
        }
    }
    // Rings around -Z and +Z, from a thousandth of a degree out.
    for degrees in [
        0.001f32, 0.01, 0.02, 0.03, 0.05, 0.1, 0.3, 1.0, 5.0, 30.0, 60.0, 89.0, 150.0, 179.99,
    ] {
        let (sin, cos) = degrees.to_radians().sin_cos();
        for i in 0..360 {
            let (y, x) = (i as f32).to_radians().sin_cos();
            directions.push(Vec3::new(sin * x, sin * y, -cos));
        }
    }

    for normal in directions {
        let Some(normal) = normal.try_normalize() else {
            continue;
        };
        for seed in [Vec3::new(0.3, 0.5, 0.2), Vec3::new(-0.7, 0.1, 0.4)] {
            let tangent = normal.cross(seed).normalize();
            let (n, t) = round_trip(normal, tangent);
            // 0.004 is about a quarter of a degree.
            assert!(n.distance(normal) < 0.004, "{normal} came back as {n}");
            assert!(
                t.distance(tangent) < 0.004,
                "tangent {tangent} of normal {normal} came back as {t}"
            );
        }
    }

    // The port must not hide the shader going back to sign().
    let math = include_str!("render_passes/shared/shared_wgsl/math.wgsl");
    let encode_wgsl = math
        .split("fn encode_octahedral(")
        .nth(1)
        .and_then(|s| s.split("\n}").next())
        .expect("encode_octahedral");
    assert!(
        encode_wgsl.contains("select(vec2<f32>(-1.0), vec2<f32>(1.0), n.xy >= vec2<f32>(0.0))"),
        "encode_octahedral must fold with a sign that is never 0"
    );
}

/// Every material family compiles as an opaque mesh of the forward path, and a
/// custom material does so with its opaque author contract unchanged.
#[test]
fn forward_opaque_modules_validate() {
    for base in [
        ShadingBase::Pbr,
        ShadingBase::Unlit,
        ShadingBase::Toon,
        ShadingBase::Flipbook,
    ] {
        for msaa in [None, Some(4)] {
            let mut key = transparent_first_party_key(base, msaa);
            key.forward_opaque = true;
            let src = ShaderTemplateMaterialTransparent::try_from(&key)
                .unwrap()
                .into_source()
                .unwrap();
            naga_validate(&src, &format!("forward opaque {base:?} msaa={msaa:?}"));
        }
    }

    let decls = crate::render_passes::geometry::shader::variant_tests::dynamic_vertex();
    for (sets, pools, mask) in [(0, 1, false), (2, 3, false), (0, 1, true), (2, 3, true)] {
        let mut key = transparent_first_party_key(ShadingBase::Custom, Some(4));
        key.forward_opaque = true;
        key.attributes.uv_sets = Some(sets);
        key.attributes.color_sets = (sets > 0).then_some(sets);
        key.texture_pool_arrays_len = pools;
        key.texture_pool_samplers_len = pools;
        key.dispatch_hash = 1;
        key.dynamic_shader_id = Some(MaterialShaderId::from_dynamic_raw(
            MaterialShaderId::DYNAMIC_START,
        ));
        key.dynamic_shader = Some(DynamicShaderInfo {
            wgsl_alpha: mask.then(|| {
                "return texture_pool_sample_nu(TextureInfo(), input.uv).a * input.material.amp;"
                    .to_string()
            }),
            shader_includes: awsm_renderer_materials::ShaderIncludes::all()
                .union(awsm_renderer_materials::ShaderIncludes::NORMAL_MAP),
            struct_decl: decls.struct_decl.clone(),
            loader_decl: decls.loader_decl.clone(),
            // Samples in non-uniform control flow, as a compute kernel may.
            wgsl_fragment: "
                var c = material_vertex_color(input, 0u).rgb * input.material.amp;
                if (input.world_position.x > 0.0) {
                    c += texture_pool_sample_nu(TextureInfo(), material_uv(input, 0u)).rgb;
                }
                c += apply_normal_map(input, vec3<f32>(0.5, 0.5, 1.0)) * material_uv_derivs(input).x;
                for (var i = 0u; i < material_pixel_light_count(input); i = i + 1u) {
                    let s = light_sample(material_pixel_light(input, i), input.world_normal, input.world_position);
                    c += s.radiance * s.n_dot_l * material_pixel_light_shadow(input, i);
                }
                c *= material_reflect(vec3<f32>(0.04), 0.1);
                return OpaqueShadingOutput(c, 1.0);"
                .to_string(),
        });
        let src = ShaderTemplateMaterialTransparent::try_from(&key)
            .unwrap()
            .into_source()
            .unwrap();
        naga_validate(
            &src,
            &format!("forward opaque custom, {sets} sets, mask={mask}"),
        );
        assert_eq!(src.contains("discard;"), mask);
    }
}

/// The forward path keeps up with the visibility path: shiny detail gets rougher
/// with the distance, and detail maps are drawn. A material pays for neither where it
/// has no use for it.
#[test]
fn forward_pbr_has_specular_aa_and_detail_maps() {
    use awsm_renderer_materials::pbr::PbrFeatures;
    const AA: [&str; 2] = ["pbr_roughness_floor(material,", "= spec_aa_widen("];
    const DETAIL: [&str; 6] = [
        "pbr_material_load_secondary_maps(material.secondary_maps_index)",
        "= detail_base_color(",
        "detail_metallic_roughness(metallic_roughness, detail,",
        "= detail_normal(",
        "= detail_occlusion(",
        "= detail_emissive(",
    ];
    let render = |key: &ShaderCacheKeyMaterialTransparent, label: &str| {
        let src = ShaderTemplateMaterialTransparent::try_from(key)
            .unwrap()
            .into_source()
            .unwrap();
        naga_validate(&src, label);
        src
    };
    for forward_opaque in [false, true] {
        for secondary_maps in [false, true] {
            for (msaa, mipmaps) in CONFIGS {
                for tangents in [false, true] {
                    let label = format!(
                        "forward_opaque={forward_opaque} secondary={secondary_maps} \
                         msaa={msaa:?} mipmaps={mipmaps} tangents={tangents}"
                    );
                    let mut key = transparent_first_party_key(ShadingBase::Pbr, msaa);
                    key.forward_opaque = forward_opaque;
                    key.mipmaps = mipmaps;
                    key.tangents = tangents;
                    key.pbr_features = PbrFeatures {
                        secondary_maps,
                        ..Default::default()
                    }
                    .bits();
                    let src = render(&key, &label);
                    for needle in AA {
                        assert_eq!(
                            src.contains(needle),
                            forward_opaque && mipmaps,
                            "{label}: {needle}"
                        );
                    }
                    for needle in DETAIL {
                        let wanted = secondary_maps && (tangents || !needle.contains("normal"));
                        assert_eq!(src.contains(needle), wanted, "{label}: {needle}");
                    }
                }
            }
        }
    }
}

/// A normal map that is only a detail map needs the tangent too: in the mesh, and on
/// the forward path in the shader.
#[test]
fn a_detail_normal_map_needs_tangents() {
    use crate::materials::{Material, MaterialAlphaMode, MaterialTexture};
    use awsm_renderer_materials::pbr::{PbrMaterial, PbrMaterialSecondaryMaps};
    let material = |normal_tex| {
        let mut pbr = PbrMaterial::new(MaterialAlphaMode::Opaque, false);
        pbr.secondary_maps = Some(PbrMaterialSecondaryMaps {
            normal_tex,
            ..Default::default()
        });
        Material::Pbr(Box::new(pbr))
    };
    let texture = MaterialTexture {
        key: Default::default(),
        sampler_key: None,
        uv_index: Some(0),
        transform_key: None,
    };
    for (material, wants) in [(material(None), false), (material(Some(texture)), true)] {
        assert_eq!(material.reads_tangents(), wants);
        assert_eq!(crate::raw_mesh::material_wants_tangents(&material), wants);
    }
}

/// A custom material that declares `ibl` and nothing else can call `sample_ibl`
/// and its two halves in the forward pass: an opaque one of the forward path as
/// in the compute kernel, and a blended one.
#[test]
fn forward_custom_material_ibl_include_validates() {
    let decls = crate::render_passes::geometry::shader::variant_tests::dynamic_vertex();
    for (forward_opaque, output) in [
        (true, "OpaqueShadingOutput(c, 1.0)"),
        (false, "TransparentShadingOutput(vec4<f32>(c, 0.5))"),
    ] {
        for msaa in [None, Some(4)] {
            let mut key = transparent_first_party_key(ShadingBase::Custom, msaa);
            key.forward_opaque = forward_opaque;
            key.dispatch_hash = 1;
            key.dynamic_shader_id = Some(MaterialShaderId::from_dynamic_raw(
                MaterialShaderId::DYNAMIC_START,
            ));
            key.dynamic_shader = Some(DynamicShaderInfo {
                wgsl_alpha: None,
                shader_includes: awsm_renderer_materials::ShaderIncludes::IBL,
                struct_decl: decls.struct_decl.clone(),
                loader_decl: decls.loader_decl.clone(),
                wgsl_fragment: format!(
                    "let n = input.world_normal;
                    let v = input.surface_to_camera;
                    var c = sample_ibl(vec3<f32>(0.8), n, v, 0.3, 0.0);
                    c += sample_ibl_diffuse(n) + sample_ibl_specular(reflect(-v, n), 0.3);
                    return {output};"
                ),
            });
            let src = ShaderTemplateMaterialTransparent::try_from(&key)
                .unwrap()
                .into_source()
                .unwrap();
            naga_validate(
                &src,
                &format!("custom ibl forward_opaque={forward_opaque} msaa={msaa:?}"),
            );
        }
    }
}

#[test]
fn forward_sky_validates() {
    use crate::render_passes::forward_sky::shader::{
        cache_key::ShaderCacheKeyForwardSky, template::ShaderTemplateForwardSky,
    };
    for reverse_z in [false, true] {
        let src = ShaderTemplateForwardSky::try_from(&ShaderCacheKeyForwardSky { reverse_z })
            .unwrap()
            .into_source()
            .unwrap();
        naga_validate(&src, "forward sky");
    }
}

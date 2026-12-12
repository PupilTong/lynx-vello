// The warp behind a projective plane. Each output pixel averages four
// rotated-grid taps, each mapped back through the inverse homography into the
// plane's premultiplied bake. A tap behind the eye or outside the bake reads
// transparent; the bake's transparent apron makes a tap at its edge
// interpolate toward transparent. `source_texel` in warp.rs is this mapping
// on the CPU.

struct Params {
    x: vec4f,
    y: vec4f,
    w: vec4f,
    size: vec4f,
    taps: array<vec4f, 2>,
    min_w: vec4f,
}

@group(0) @binding(0) var source: texture_2d<f32>;
@group(0) @binding(1) var source_sampler: sampler;

@group(1) @binding(0) var<uniform> params: Params;

@vertex
fn vs_full(@builtin(vertex_index) index: u32) -> @builtin(position) vec4f {
    let x = f32(i32(index) / 2) * 4.0 - 1.0;
    let y = f32(i32(index) & 1) * 4.0 - 1.0;
    return vec4f(x, y, 0.0, 1.0);
}

fn tap(pixel: vec2f) -> vec4f {
    let lifted = vec3f(pixel, 1.0);
    let w = dot(params.w.xyz, lifted);
    if !(w > params.min_w.x) {
        return vec4f(0.0);
    }
    let texel = vec2f(dot(params.x.xyz, lifted), dot(params.y.xyz, lifted)) / w;
    if any(texel < vec2f(0.0)) || any(texel > params.size.xy) {
        return vec4f(0.0);
    }
    return textureSampleLevel(source, source_sampler, texel * params.size.zw, 0.0);
}

@fragment
fn fs_warp(@builtin(position) position: vec4f) -> @location(0) vec4f {
    let sum = tap(position.xy + params.taps[0].xy)
        + tap(position.xy + params.taps[0].zw)
        + tap(position.xy + params.taps[1].xy)
        + tap(position.xy + params.taps[1].zw);
    return sum * 0.25;
}

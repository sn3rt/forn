// Example custom post-process fragment shader for `forn`.
// Enable in ~/.config/forn/init.lua:
//   forn.window = { shader = "~/Projects/forn/examples/cursor-trail.wgsl" }
//
// `forn` automatically injects:
//   - `post: PostUniform { resolution, time, bell_age, cursor_pos, prev_cursor_pos, cursor_size, cursor_age }`
//   - `screen_tex: texture_2d<f32>, screen_samp: sampler`
//   - `kine` WGSL helpers: `kine_simplex2d`, `kine_crt_collapse`, `kine_ember_mask`,
//     `kine_shockwave`, and `kine_cursor_smear`.

@fragment
fn fs_main(@builtin(position) frag: vec4<f32>, @location(0) uv: vec2<f32>) -> @location(0) vec4<f32> {
    var col = textureSample(screen_tex, screen_samp, uv);

    // Subtle animated cursor trail smear via `kine::shaders::wgsl::CURSOR_SMEAR`.
    let trail = kine_cursor_smear(
        frag.xy,
        post.prev_cursor_pos,
        post.cursor_pos,
        post.cursor_size,
        post.cursor_age,
        0.14,
    ) * 0.25;
    if (trail > 0.0) {
        col = vec4<f32>(col.rgb + vec3<f32>(0.48, 0.64, 0.97) * trail, col.a);
    }

    // Gentle visual-bell pulse (fades over 180 ms).
    if (post.bell_age < 0.18) {
        let pulse = (1.0 - post.bell_age / 0.18) * 0.14;
        col = vec4<f32>(col.rgb + vec3<f32>(pulse), col.a);
    }

    return col;
}

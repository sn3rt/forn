// Example custom post-process fragment shader for `forn`.
// Enable in ~/.config/forn/init.lua:
//   forn.window = { shader = "~/Projects/forn/examples/cursor-trail.wgsl" }
//
// `forn` automatically provides:
//   post: PostUniform { resolution, time, bell_age, cursor_pos, prev_cursor_pos, cursor_size, cursor_age }
//   screen_tex: texture_2d<f32>, screen_samp: sampler

@fragment
fn fs_main(@builtin(position) frag: vec4<f32>, @location(0) uv: vec2<f32>) -> @location(0) vec4<f32> {
    var col = textureSample(screen_tex, screen_samp, uv);

    // Subtle animated cursor trail smear (fades over 140 ms).
    if (post.cursor_age < 0.14) {
        let fade = 1.0 - (post.cursor_age / 0.14);
        let a = post.prev_cursor_pos + post.cursor_size * 0.5;
        let b = post.cursor_pos + post.cursor_size * 0.5;
        let ab = b - a;
        let len_sq = dot(ab, ab);
        if (len_sq > 4.0) {
            let t = clamp(dot(frag.xy - a, ab) / len_sq, 0.0, 1.0);
            let closest = a + ab * t;
            let dist = length(frag.xy - closest);
            let radius = max(post.cursor_size.x, post.cursor_size.y) * 0.45;
            let trail = smoothstep(radius, 0.0, dist) * fade * fade * 0.25;
            col = vec4<f32>(col.rgb + vec3<f32>(0.48, 0.64, 0.97) * trail, col.a);
        }
    }

    // Gentle visual-bell pulse (fades over 180 ms).
    if (post.bell_age < 0.18) {
        let pulse = (1.0 - post.bell_age / 0.18) * 0.14;
        col = vec4<f32>(col.rgb + vec3<f32>(pulse), col.a);
    }

    return col;
}

precision highp float;
varying vec2 v_coords;
uniform vec2 size;
uniform float alpha;
uniform vec4 shape; // unshifted window center and half-size, local to shadow bounds
uniform vec4 clip_shape;
uniform float clip_radius;
uniform vec2 offset;
uniform float radius;
uniform float spread;
uniform float softness;
uniform vec4 fill;
#ifdef DEBUG_FLAGS
uniform float tint;
#endif

float rounded_distance(vec2 p, vec2 half_size, float r) {
    vec2 q = abs(p) - half_size + r;
    return length(max(q, 0.0)) + min(max(q.x, q.y), 0.0) - r;
}

void main() {
    vec2 position = v_coords * size;
    vec2 p = position - shape.xy;
    // Keep translucent windows clear even when the shadow is displaced.
    float outside = smoothstep(-0.5, 0.5, rounded_distance(p, shape.zw, radius));
    float d = rounded_distance(p - offset, shape.zw + spread, max(radius + spread, 0.0));
    float falloff = 1.0 - smoothstep(-softness, softness, d);
    vec4 color = fill * alpha;
#ifdef DEBUG_FLAGS
    if (tint == 1.0)
        color = vec4(0.0, 0.2, 0.0, 0.2) + color * 0.8;
#endif
    if (clip_radius > 0.0) {
        float edge = rounded_distance(position - clip_shape.xy, clip_shape.zw, clip_radius);
        falloff *= 1.0 - smoothstep(-0.5, 0.5, edge);
    }
    gl_FragColor = color * (outside * falloff);
}

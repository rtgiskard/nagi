#ifdef EXTERNAL
#extension GL_OES_EGL_image_external : require
#endif

precision highp float;
varying vec2 v_coords;
uniform float alpha;
uniform vec4 shape; // center and half-size in element-local physical pixels
uniform float radius;
#ifdef TEXTURED
uniform mat3 tex_matrix;
uniform vec4 bounds;
#ifdef EXTERNAL
uniform samplerExternalOES tex;
#else
uniform sampler2D tex;
#endif
#else
uniform vec2 size;
uniform vec4 fill;
uniform vec4 end_color;
uniform vec3 gradient;
uniform float stroke;
#endif
#ifdef DEBUG_FLAGS
uniform float tint;
#endif

float coverage(vec2 p, vec2 half_size, float r) {
    vec2 q = abs(p) - half_size + r;
    float distance_to_edge = length(max(q, 0.0)) + min(max(q.x, q.y), 0.0) - r;
    return 1.0 - smoothstep(-0.5, 0.5, distance_to_edge);
}

void main() {
#ifdef TEXTURED
    // Smithay maps local physical coordinates to UVs with orthogonal axes.
    // Undo that mapping before clamping samples, including flips and crops.
    vec2 uv = v_coords - tex_matrix[2].xy;
    vec2 x = tex_matrix[0].xy;
    vec2 y = tex_matrix[1].xy;
    vec2 position = vec2(dot(uv, x) / dot(x, x), dot(uv, y) / dot(y, y));
    vec4 color = texture2D(tex, clamp(v_coords, bounds.xy, bounds.zw));
#ifdef NO_ALPHA
    color.a = 1.0;
#endif
#else
    vec2 position = v_coords * size;
    float t = clamp(dot(gradient, vec3(position, 1.0)), 0.0, 1.0);
    vec4 color = mix(fill, end_color, t);
#endif
    vec2 p = position - shape.xy;
    float mask = coverage(p, shape.zw, radius);
#ifndef TEXTURED
    if (stroke > 0.0 && stroke < min(shape.z, shape.w))
        mask -= coverage(p, shape.zw - stroke, max(radius - stroke, 0.0));
#endif
    color *= alpha;
#ifdef DEBUG_FLAGS
    if (tint == 1.0)
        color = vec4(0.0, 0.2, 0.0, 0.2) + color * 0.8;
#endif
    gl_FragColor = color * max(mask, 0.0);
}

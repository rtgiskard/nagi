#version 100
//_DEFINES_
#ifdef EXTERNAL
#extension GL_OES_EGL_image_external : require
#endif

precision highp float;
#ifdef EXTERNAL
uniform samplerExternalOES tex;
#else
uniform sampler2D tex;
#endif
uniform float alpha;
uniform vec4 kernel; // sample step, half a texel
uniform vec2 finish_color; // saturation, noise amplitude
varying vec2 v_coords;
#ifdef DEBUG_FLAGS
uniform float tint;
#endif

vec3 sample_backdrop(float offset) {
    vec2 uv = v_coords + offset * kernel.xy;
    return texture2D(tex, clamp(uv, kernel.zw, vec2(1.0) - kernel.zw)).rgb;
}

void main() {
    // Nine-tap Gaussian with adjacent taps combined by linear filtering.
    vec3 color = 0.227027 * sample_backdrop(0.0)
               + 0.316216 * (sample_backdrop(1.384615) + sample_backdrop(-1.384615))
               + 0.070270 * (sample_backdrop(3.230769) + sample_backdrop(-3.230769));
    if (finish_color.x != 1.0) {
        float luma = dot(color, vec3(0.2126, 0.7152, 0.0722));
        color = mix(vec3(luma), color, finish_color.x);
    }
    if (finish_color.y > 0.0) {
        // Stable across partial repaints: anchor the grain to output pixels.
        float grain = fract(52.9829189 * fract(dot(gl_FragCoord.xy, vec2(0.06711056, 0.00583715))));
        color += (grain - 0.5) * finish_color.y;
    }
#ifdef DEBUG_FLAGS
    if (tint == 1.0)
        color = vec3(0.0, 0.2, 0.0) + color * 0.8;
#endif
    gl_FragColor = vec4(color, 1.0) * alpha;
}

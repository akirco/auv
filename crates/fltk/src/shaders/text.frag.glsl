#version 330 core
in vec2 vUv;
uniform sampler2D uTex;
uniform vec4 uColor;   // rgb + 整体 alpha；纹理 R 通道是字形覆盖率
out vec4 FragColor;
void main() {
    float coverage = texture(uTex, vUv).r;
    FragColor = vec4(uColor.rgb, uColor.a * coverage);
}

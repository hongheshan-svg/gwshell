// Turns the FP16 scRGB desktop of a display in HDR into the 8-bit picture an
// SDR screen shows. `hdr.rs` has the same maths in plain Rust, and a test
// keeps the constants of the two the same: change them together.
static const float LUMA_R = 0.2126;
static const float LUMA_G = 0.7152;
static const float LUMA_B = 0.0722;
static const float SRGB_LINEAR_END = 0.0031308;
static const float SRGB_LINEAR_SLOPE = 12.92;
static const float SRGB_SCALE = 1.055;
static const float SRGB_OFFSET = 0.055;
static const float SRGB_GAMMA = 2.4;

cbuffer Params : register(b0)
{
    // Multiplies scRGB so that the white of SDR programs is 1.0.
    float white_scale;
    float3 unused;
};

Texture2D<float4> desktop : register(t0);

float4 vs(uint id : SV_VertexID) : SV_Position
{
    // One triangle that covers the whole target.
    float2 uv = float2((id << 1) & 2, id & 2);
    return float4(uv * float2(2.0, -2.0) + float2(-1.0, 1.0), 0.0, 1.0);
}

float srgb(float x)
{
    return x <= SRGB_LINEAR_END
        ? SRGB_LINEAR_SLOPE * x
        : SRGB_SCALE * pow(x, 1.0 / SRGB_GAMMA) - SRGB_OFFSET;
}

float4 ps(float4 position : SV_Position) : SV_Target
{
    float3 c = desktop.Load(int3(int2(position.xy), 0)).rgb * white_scale;
    if (!all(isfinite(c)))
    {
        c = float3(0.0, 0.0, 0.0);
    }
    float luma = dot(c, float3(LUMA_R, LUMA_G, LUMA_B));
    float low = min(c.r, min(c.g, c.b));
    if (low < 0.0)
    {
        // Outside of BT.709: move towards grey until nothing is negative.
        c = luma <= 0.0 ? float3(0.0, 0.0, 0.0) : luma + (c - luma) * (luma / (luma - low));
    }
    float high = max(c.r, max(c.g, c.b));
    if (high > 1.0)
    {
        // Brighter than SDR white: dim, keeping the hue.
        c = c / high;
    }
    return float4(srgb(c.r), srgb(c.g), srgb(c.b), 1.0);
}

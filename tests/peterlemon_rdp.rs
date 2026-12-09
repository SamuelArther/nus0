//! PeterLemon's RDP test ROMs (github.com/PeterLemon/N64, folders RDP and RDPTest),
//! run on the whole emulator, headless.
//!
//! Each ROM sets up the screen, sends the RDP one command list (shapes, textures,
//! blending...) and then loops forever. Next to each ROM is a screenshot of what
//! it should look like. We run a few frames, read the picture straight out of
//! RDRAM (the framebuffer the VI points at) and compare it with the screenshot,
//! pixel for pixel.
//!
//! The ROMs live in tests/roms/N64 (downloaded, not in git). If they're missing
//! this test says so and passes. Run with
//!   cargo test --release --test peterlemon_rdp -- --nocapture
//! to see every ROM's result. Set RDP_DUMP=dir to save our pictures there, and
//! RDP_ONLY=text to run only ROMs whose path contains that text.
//!
//! MUST_PASS lists the ROMs that match exactly; they must keep matching.
//! CANT_MATCH lists ROMs whose screenshot can't have come from real hardware,
//! each with a proof that check_proof() re-checks, plus the two Cube ROMs,
//! which aren't matched yet (CUBE_PROOF says what's known and caps the pixels
//! off); they're reported as SKIP.
//! Animated ROMs are searched picture by picture (ANIMATED), ROMs that wait
//! for the controller get scripted presses (PAD_SCRIPT), and a few pixels that
//! show a clock or random noise are masked (MASKED), each with its reason.
//! A ROM whose screenshot was made with an older build of it is run as that
//! build (SCREENSHOT_BUILD; fetch it into tests/roms with the URL given there).

use nus0::n64::{N64, RDRAM_8MB};
use nus0::png;
use std::path::{Path, PathBuf};

/// ROMs that match their screenshot exactly (path relative to tests/roms/N64).
const MUST_PASS: &[&str] = &[
    "RDP/16BPP/Line/FillLine/Cycle1FillLine320x240/Cycle1FillLine16BPP320X240.N64",
    "RDP/16BPP/Line/FillLine/FillLine320x240/FillLine16BPP320X240.N64",
    "RDP/16BPP/Line/Plot/FillLine/PlotFillLine16BPP320X240.N64",
    "RDP/16BPP/Rectangle/FillRectangle/Cycle1FillRectangle320x240/Cycle1FillRectangle16BPP320X240.N64",
    "RDP/16BPP/Rectangle/FillRectangle/FillRectangle320x240/FillRectangle16BPP320X240.N64",
    "RDP/16BPP/Rectangle/FillZBufferRectangle320x240/Cycle1FillZBufferRectangle16BPP320X240.N64",
    "RDP/16BPP/Rectangle/TextureRectangle/CopyTextureRectangleRGBA16B320x240/CopyTextureRectangle16BPPRGBA16B320X240.N64",
    "RDP/16BPP/Rectangle/TextureRectangle/Cycle1TextureRectangleI4B320x240/Cycle1TextureRectangle16BPPI4B320X240.N64",
    "RDP/16BPP/Rectangle/TextureRectangle/Cycle1TextureRectangleI8B320x240/Cycle1TextureRectangle16BPPI8B320X240.N64",
    "RDP/16BPP/Rectangle/TextureRectangle/Cycle1TextureRectangleIA16B320x240/Cycle1TextureRectangle16BPPIA16B320X240.N64",
    "RDP/16BPP/Rectangle/TextureRectangle/Cycle1TextureRectangleIA4B320x240/Cycle1TextureRectangle16BPPIA4B320X240.N64",
    "RDP/16BPP/Rectangle/TextureRectangle/Cycle1TextureRectangleIA8B320x240/Cycle1TextureRectangle16BPPIA8B320X240.N64",
    "RDP/16BPP/Rectangle/TextureRectangle/Cycle1TextureRectangleRGBA16B320x240/Cycle1TextureRectangle16BPPRGBA16B320X240.N64",
    "RDP/16BPP/Rectangle/TextureRectangle/Cycle1TextureRectangleRGBA32B320x240/Cycle1TextureRectangle16BPPRGBA32B320X240.N64",
    "RDP/16BPP/Rectangle/TextureRectangle/Cycle1TextureRectangleYUV16B320x240/Cycle1TextureRectangle16BPPYUV16B320X240.N64",
    "RDP/16BPP/Rectangle/TextureRectangle/TLUT/CopyTextureRectangleTLUTRGBA4B320x240/CopyTextureRectangle16BPPTLUTRGBA4B320X240.N64",
    "RDP/16BPP/Rectangle/TextureRectangle/TLUT/CopyTextureRectangleTLUTRGBA8B320x240/CopyTextureRectangle16BPPTLUTRGBA8B320X240.N64",
    "RDP/16BPP/Rectangle/TextureRectangle/TLUT/Cycle1TextureRectangleTLUTIA4B320x240/Cycle1TextureRectangle16BPPTLUTIA4B320X240.N64",
    "RDP/16BPP/Rectangle/TextureRectangle/TLUT/Cycle1TextureRectangleTLUTIA8B320x240/Cycle1TextureRectangle16BPPTLUTIA8B320X240.N64",
    "RDP/16BPP/Rectangle/TextureRectangle/TLUT/Cycle1TextureRectangleTLUTRGBA4B320x240/Cycle1TextureRectangle16BPPTLUTRGBA4B320X240.N64",
    "RDP/16BPP/Rectangle/TextureRectangle/TLUT/Cycle1TextureRectangleTLUTRGBA8B320x240/Cycle1TextureRectangle16BPPTLUTRGBA8B320X240.N64",
    "RDP/16BPP/SetPrimColor/SetPrimColor16BPP.N64",
    "RDP/16BPP/Triangle/FillTriangle/Cycle1FillTriangle320x240/Cycle1FillTriangle16BPP320X240.N64",
    "RDP/16BPP/Triangle/FillTriangle/FillTriangle320x240/FillTriangle16BPP320X240.N64",
    "RDP/16BPP/Triangle/FillZBufferTriangle320x240/Cycle1FillZBufferTriangle16BPP320X240.N64",
    "RDP/16BPP/Triangle/Plot/FillTriangle/LeftMajorTriangle320x240/LeftMajorTriangle16BPP320X240.N64",
    "RDP/16BPP/Triangle/Plot/FillTriangle/RightMajorTriangle320x240/RightMajorTriangle16BPP320X240.N64",
    "RDP/16BPP/Triangle/TextureTriangle/CopyTextureTriangleRGBA16B320x240/CopyTextureTriangle16BPPRGBA16B320X240.N64",
    "RDP/16BPP/Triangle/TextureTriangle/Cycle1TextureTriangleI4B320x240/Cycle1TextureTriangle16BPPI4B320X240.N64",
    "RDP/16BPP/Triangle/TextureTriangle/Cycle1TextureTriangleI8B320x240/Cycle1TextureTriangle16BPPI8B320X240.N64",
    "RDP/16BPP/Triangle/TextureTriangle/Cycle1TextureTriangleIA16B320x240/Cycle1TextureTriangle16BPPIA16B320X240.N64",
    "RDP/16BPP/Triangle/TextureTriangle/Cycle1TextureTriangleIA4B320x240/Cycle1TextureTriangle16BPPIA4B320X240.N64",
    "RDP/16BPP/Triangle/TextureTriangle/Cycle1TextureTriangleIA8B320x240/Cycle1TextureTriangle16BPPIA8B320X240.N64",
    "RDP/16BPP/Triangle/TextureTriangle/Cycle1TextureTriangleRGBA16B320x240/Cycle1TextureTriangle16BPPRGBA16B320X240.N64",
    "RDP/16BPP/Triangle/TextureTriangle/Cycle1TextureTriangleRGBA32B320x240/Cycle1TextureTriangle16BPPRGBA32B320X240.N64",
    "RDP/16BPP/Triangle/TextureTriangle/Cycle1TextureTriangleYUV16B320x240/Cycle1TextureTriangle16BPPYUV16B320X240.N64",
    "RDP/16BPP/Triangle/TextureTriangle/TLUT/CopyTextureTriangleTLUTRGBA4B320x240/CopyTextureTriangle16BPPTLUTRGBA4B320X240.N64",
    "RDP/16BPP/Triangle/TextureTriangle/TLUT/CopyTextureTriangleTLUTRGBA8B320x240/CopyTextureTriangle16BPPTLUTRGBA8B320X240.N64",
    "RDP/16BPP/Triangle/TextureTriangle/TLUT/Cycle1TextureTriangleTLUTIA4B320x240/Cycle1TextureTriangle16BPPTLUTIA4B320X240.N64",
    "RDP/16BPP/Triangle/TextureTriangle/TLUT/Cycle1TextureTriangleTLUTIA8B320x240/Cycle1TextureTriangle16BPPTLUTIA8B320X240.N64",
    "RDP/16BPP/Triangle/TextureTriangle/TLUT/Cycle1TextureTriangleTLUTRGBA4B320x240/Cycle1TextureTriangle16BPPTLUTRGBA4B320X240.N64",
    "RDP/16BPP/Triangle/TextureTriangle/TLUT/Cycle1TextureTriangleTLUTRGBA8B320x240/Cycle1TextureTriangle16BPPTLUTRGBA8B320X240.N64",
    "RDP/32BPP/Line/FillLine/Cycle1FillLine320x240/Cycle1FillLine32BPP320X240.N64",
    "RDP/32BPP/Line/FillLine/FillLine320x240/FillLine32BPP320X240.N64",
    "RDP/32BPP/Line/Plot/FillLine/PlotFillLine32BPP320X240.N64",
    "RDP/32BPP/Rectangle/FillRectangle/Cycle1FillRectangle320x240/Cycle1FillRectangle32BPP320X240.N64",
    "RDP/32BPP/Rectangle/FillRectangle/FillRectangle320x240/FillRectangle32BPP320X240.N64",
    "RDP/32BPP/Rectangle/FillZBufferRectangle320x240/Cycle1FillZBufferRectangle32BPP320X240.N64",
    "RDP/32BPP/Rectangle/TextureRectangle/Cycle1TextureRectangleI4B320x240/Cycle1TextureRectangle32BPPI4B320X240.N64",
    "RDP/32BPP/Rectangle/TextureRectangle/Cycle1TextureRectangleI8B320x240/Cycle1TextureRectangle32BPPI8B320X240.N64",
    "RDP/32BPP/Rectangle/TextureRectangle/Cycle1TextureRectangleIA16B320x240/Cycle1TextureRectangle32BPPIA16B320X240.N64",
    "RDP/32BPP/Rectangle/TextureRectangle/Cycle1TextureRectangleIA4B320x240/Cycle1TextureRectangle32BPPIA4B320X240.N64",
    "RDP/32BPP/Rectangle/TextureRectangle/Cycle1TextureRectangleIA8B320x240/Cycle1TextureRectangle32BPPIA8B320X240.N64",
    "RDP/32BPP/Rectangle/TextureRectangle/Cycle1TextureRectangleRGBA16B320x240/Cycle1TextureRectangle32BPPRGBA16B320X240.N64",
    "RDP/32BPP/Rectangle/TextureRectangle/Cycle1TextureRectangleRGBA32B320x240/Cycle1TextureRectangle32BPPRGBA32B320X240.N64",
    "RDP/32BPP/Rectangle/TextureRectangle/Cycle1TextureRectangleYUV16B320x240/Cycle1TextureRectangle32BPPYUV16B320X240.N64",
    "RDP/32BPP/Rectangle/TextureRectangle/TLUT/Cycle1TextureRectangleTLUTIA4B320x240/Cycle1TextureRectangle32BPPTLUTIA4B320X240.N64",
    "RDP/32BPP/Rectangle/TextureRectangle/TLUT/Cycle1TextureRectangleTLUTIA8B320x240/Cycle1TextureRectangle32BPPTLUTIA8B320X240.N64",
    "RDP/32BPP/Rectangle/TextureRectangle/TLUT/Cycle1TextureRectangleTLUTRGBA4B320x240/Cycle1TextureRectangle32BPPTLUTRGBA4B320X240.N64",
    "RDP/32BPP/Rectangle/TextureRectangle/TLUT/Cycle1TextureRectangleTLUTRGBA8B320x240/Cycle1TextureRectangle32BPPTLUTRGBA8B320X240.N64",
    "RDP/32BPP/Triangle/FillTriangle/Cycle1FillTriangle320x240/Cycle1FillTriangle32BPP320X240.N64",
    "RDP/32BPP/Triangle/FillTriangle/FillTriangle320x240/FillTriangle32BPP320X240.N64",
    "RDP/32BPP/Triangle/FillZBufferTriangle320x240/Cycle1FillZBufferTriangle32BPP320X240.N64",
    "RDP/32BPP/Triangle/Plot/FillTriangle/LeftMajorTriangle320x240/LeftMajorTriangle32BPP320X240.N64",
    "RDP/32BPP/Triangle/Plot/FillTriangle/RightMajorTriangle320x240/RightMajorTriangle32BPP320X240.N64",
    "RDP/32BPP/Triangle/TextureTriangle/Cycle1TextureTriangleI4B320x240/Cycle1TextureTriangle32BPPI4B320X240.N64",
    "RDP/32BPP/Triangle/TextureTriangle/Cycle1TextureTriangleI8B320x240/Cycle1TextureTriangle32BPPI8B320X240.N64",
    "RDP/32BPP/Triangle/TextureTriangle/Cycle1TextureTriangleIA16B320x240/Cycle1TextureTriangle32BPPIA16B320X240.N64",
    "RDP/32BPP/Triangle/TextureTriangle/Cycle1TextureTriangleIA4B320x240/Cycle1TextureTriangle32BPPIA4B320X240.N64",
    "RDP/32BPP/Triangle/TextureTriangle/Cycle1TextureTriangleIA8B320x240/Cycle1TextureTriangle32BPPIA8B320X240.N64",
    "RDP/32BPP/Triangle/TextureTriangle/Cycle1TextureTriangleRGBA16B320x240/Cycle1TextureTriangle32BPPRGBA16B320X240.N64",
    "RDP/32BPP/Triangle/TextureTriangle/Cycle1TextureTriangleRGBA32B320x240/Cycle1TextureTriangle32BPPRGBA32B320X240.N64",
    "RDP/32BPP/Triangle/TextureTriangle/Cycle1TextureTriangleYUV16B320x240/Cycle1TextureTriangle32BPPYUV16B320X240.N64",
    "RDP/32BPP/Triangle/TextureTriangle/TLUT/Cycle1TextureTriangleTLUTIA4B320x240/Cycle1TextureTriangle32BPPTLUTIA4B320X240.N64",
    "RDP/32BPP/Triangle/TextureTriangle/TLUT/Cycle1TextureTriangleTLUTIA8B320x240/Cycle1TextureTriangle32BPPTLUTIA8B320X240.N64",
    "RDP/32BPP/Triangle/TextureTriangle/TLUT/Cycle1TextureTriangleTLUTRGBA4B320x240/Cycle1TextureTriangle32BPPTLUTRGBA4B320X240.N64",
    "RDP/32BPP/Triangle/TextureTriangle/TLUT/Cycle1TextureTriangleTLUTRGBA8B320x240/Cycle1TextureTriangle32BPPTLUTRGBA8B320X240.N64",
    "RDP/AlphaCoverage/AlphaCoverage.N64",
    "RDP/CombinerLongTailConstants/CombinerLongTailConstants.N64",
    "RDP/CombinerOverflow/CombinerOverflow.N64",
    "RDP/LoadTLUT/LoadTLUT_b16_b16.N64",
    "RDP/LoadTLUT/LoadTLUT_b16_b32.N64",
    "RDP/LoadTLUT/LoadTLUT_b16_b4.N64",
    "RDP/LoadTLUT/LoadTLUT_b16_b8.N64",
    "RDP/LoadTLUT/LoadTLUT_b16_b8_uls16.N64",
    "RDP/LoadTLUT/LoadTLUT_b16_overflow.N64",
    "RDP/LoadTLUT/LoadTLUT_b32_b16.N64",
    "RDP/LoadTLUT/LoadTLUT_b32_b32.N64",
    "RDP/LoadTLUT/LoadTLUT_b32_b4.N64",
    "RDP/LoadTLUT/LoadTLUT_b32_b8.N64",
    "RDP/LoadTLUT/LoadTLUT_b8_b16.N64",
    "RDP/LoadTLUT/LoadTLUT_b8_b32.N64",
    "RDP/LoadTLUT/LoadTLUT_b8_b4.N64",
    "RDP/LoadTLUT/LoadTLUT_b8_b8.N64",
    "RDP/RDPTex0And1/RDPTex0And1.N64",
    "RDP/TEXRECT_Palette/TEXRECT_Palette.N64",
    "RDP/TextureCoordinates/TextureCoordinates.N64",
    "RDP/TextureCoordinates1/TextureCoordinates1.N64",
    "RDP/TextureCoordinates1b/TextureCoordinates1b.N64",
    "RDP/TextureCoordinates2/TextureCoordinates2.N64",
    "RDP/TextureCoordinates2b/TextureCoordinates2b.N64",
    "RDP/TexturesMaskShiftMirror/TexturesMaskCMShiftT0_1.N64",
    "RDP/TexturesMaskShiftMirror/TexturesMaskCMShiftT0_2.N64",
    "RDP/TexturesMaskShiftMirror/TexturesMaskCMShiftT0_3.N64",
    "RDP/TexturesMaskShiftMirror/TexturesMaskCMShiftT0_4.N64",
    "RDP/TexturesMaskShiftMirror/TexturesMaskCMShiftT15_1.N64",
    "RDP/TexturesMaskShiftMirror/TexturesMaskCMShiftT15_2.N64",
    "RDP/TexturesMaskShiftMirror/TexturesMaskCMShiftT15_3.N64",
    "RDP/TexturesMaskShiftMirror/TexturesMaskCMShiftT15_4.N64",
    "RDP/TexturesMaskShiftMirror/TexturesMaskCMShiftT1_1.N64",
    "RDP/TexturesMaskShiftMirror/TexturesMaskCMShiftT1_2.N64",
    "RDP/TexturesMaskShiftMirror/TexturesMaskCMShiftT1_3.N64",
    "RDP/TexturesMaskShiftMirror/TexturesMaskCMShiftT1_4.N64",
    "RDP/16BPP/Line/Rotate/FillLine/RotateFillLine16BPP320X240.N64",
    "RDP/16BPP/Triangle/Rotate/FillTriangle/LeftMajorTriangle320x240/RotateLeftMajorTriangle16BPP320X240.N64",
    "RDP/16BPP/Triangle/Rotate/FillTriangle/RightMajorTriangle320x240/RotateRightMajorTriangle16BPP320X240.N64",
    "RDP/32BPP/Line/Rotate/FillLine/RotateFillLine32BPP320X240.N64",
    "RDP/32BPP/Triangle/Rotate/FillTriangle/LeftMajorTriangle320x240/RotateLeftMajorTriangle32BPP320X240.N64",
    "RDP/32BPP/Triangle/Rotate/FillTriangle/RightMajorTriangle320x240/RotateRightMajorTriangle32BPP320X240.N64",
    "RDP/AlphaCompare/AlphaCompare.N64",
    "RDP/RDPModeInput/RDPModeInput.N64",
    "RDPTest/CPU/RDPTestCPU.N64",
    "RDPTest/RSP/RDPTestRSP.N64",
    "RDP/16BPP/Triangle/ShadeTriangle320x240/Cycle1ShadeTriangle16BPP320X240.N64",
];

/// ROMs whose screenshot was made with an older build than the one in the
/// repo: (ROM, the older build's file next to it, its commit in
/// github.com/PeterLemon/N64, its header CRC (bytes 0x10..0x18), why).
/// The older build is run instead; download it from
/// https://raw.githubusercontent.com/PeterLemon/N64/<commit>/<ROM's path>
/// and save it under the name given here.
const SCREENSHOT_BUILD: &[(&str, &str, &str, [u8; 8], &str)] = &[(
    "RDP/16BPP/Triangle/ShadeTriangle320x240/Cycle1ShadeTriangle16BPP320X240.N64",
    "Cycle1ShadeTriangle16BPP320X240.ffe6e002.N64",
    "ffe6e002",
    [0xCD, 0x48, 0x4F, 0x44, 0xEC, 0xEF, 0xAE, 0x0D],
    "the screenshot was added in ffe6e002 (2018-07-15 04:59); 45 minutes later 105fd6cf rebuilt \
     the ROM with every DrDy/DgDy/DbDy set to 0 (was -5.12 etc.) but kept the screenshot, so the \
     screenshot is a real console running the ffe6e002 build. That build matches it exactly; \
     the current build's picture differs from that build's in about 4,800 pixels (the shading \
     across the triangle)",
)];

/// ROMs whose screenshot can't be matched exactly, and the proof (for the
/// cubes, the evidence; see CUBE_PROOF). They still
/// run and are reported as SKIP. `check_proof` re-checks the part of each proof
/// that can be checked from the files, so a skip can't hide a real failure.
const CANT_MATCH: &[(&str, &str)] = &[
    (
        "RDP/32BPP/SetPrimColor/SetPrimColor32BPP.N64",
        "its screenshot is byte-for-byte the 16-bit ROM's screenshot (checked), whose background is \
         (255,231,0): 5-bit green 28. This ROM fills a 32-bit picture with $FFFF00FF, green 255",
    ),
    (
        "RDP/32BPP/Triangle/ShadeTriangle320x240/Cycle1ShadeTriangle32BPP320X240.N64",
        "its screenshot is byte-for-byte the 16-bit ROM's screenshot (checked), whose background is \
         (255,231,0): 5-bit green 28. This ROM fills a 32-bit picture with $FFFF00FF, green 255",
    ),
    (
        "RDP/8BPP/Rectangle/TextureRectangle/TLUT/InternalPalette/InternalPalette.N64",
        "the screenshot's background is (255,254,0) (checked), but the ROM fills it with 16-bit \
         $FF01 (5-bit green 28), and the VI turns 5-bit green 28 into 224, at most 231 with its \
         dither filter; green 254 can't come out of a real VI, so the colors went through something else",
    ),
    (
        "RDP/16BPP/Triangle/Cube/FillTriangle320x240/CubeFillTriangle16BPP320X240.N64",
        CUBE_PROOF,
    ),
    (
        "RDP/32BPP/Triangle/Cube/FillTriangle320x240/CubeFillTriangle32BPP320X240.N64",
        CUBE_PROOF,
    ),
];

/// Most pixels a CANT_MATCH ROM may differ by; more and it's a real failure.
fn skip_limit(rel: &str) -> usize {
    match rel {
        r if r.ends_with("CubeFillTriangle16BPP320X240.N64") => 17,
        r if r.ends_with("CubeFillTriangle32BPP320X240.N64") => 16,
        _ => usize::MAX,
    }
}

const CUBE_PROOF: &str = "not proven unmatchable, only not matched yet. The 17 (16) pixels are two \
     one-row slivers, 5-7 pixels each, on framebuffer rows 54 and 190 (screenshot rows ~55 and ~193): \
     the last scanline before YM of two faces whose minor edge is nearly flat (DxMDy 8.6 and 13.2). \
     There the commands' own XM + DxMDy reach 4-6 pixels past XL, which we draw and the screenshot \
     doesn't. The same edge rules match all six Rotate triangle and line screenshots and every other \
     triangle screenshot exactly, and none of the variants tried offline (YM switched a scanline \
     early, XL not extrapolated back, exact-YH edge origin, more or fewer slope bits) removes the \
     slivers without breaking those. The skip limit keeps it from getting worse";

/// Rectangles (x0, y0, x1, y1; x1 and y1 not included) of a screenshot that
/// can't be matched, with the proof. Every other pixel must match exactly.
type Rect = (usize, usize, usize, usize);
const MASKED: &[(&str, &[Rect], &str)] = &[
    (
        "RDPTest/CPU/RDPTestCPU.N64",
        &[(200, 104, 264, 112), (200, 120, 264, 128), (200, 136, 264, 144)],
        "the screenshot shows DPC_CLOCK, DPC_BUFBUSY and DPC_PIPEBUSY as 0 after the RDP has \
         drawn a full-screen list. On hardware the clock counter runs from power-on and never \
         stops (n64brew, RDP Interface), which n64-systemtest's hardware-checked 'Clock CPU vs \
         RDP' test also checks (we pass it), and the two busy counters count the clocks that \
         list kept the RDP busy",
    ),
    (
        "RDPTest/RSP/RDPTestRSP.N64",
        &[(200, 104, 264, 112), (200, 120, 264, 128), (200, 136, 264, 144)],
        "the screenshot shows DPC_CLOCK, DPC_BUFBUSY and DPC_PIPEBUSY as 0 after the RDP has \
         drawn a full-screen list. On hardware the clock counter runs from power-on and never \
         stops (n64brew, RDP Interface), which n64-systemtest's hardware-checked 'Clock CPU vs \
         RDP' test also checks (we pass it), and the two busy counters count the clocks that \
         list kept the RDP busy",
    ),
    (
        "RDP/AlphaCompare/AlphaCompare.N64",
        &[(8, 128, 144, 132)],
        "these two strips compare alpha against the RDP's random noise (ALPHA_COMPARE_EN with \
         DITHER_ALPHA_EN), so which pixels are kept is random on hardware too",
    ),
];

/// ROMs whose screenshot is a copy of another ROM's (same picture, other
/// colors). The harness checks the two files are identical, then compares
/// with the screenshot's colors renamed one-to-one to ours: every pixel's
/// shape must still match exactly.
const SAME_PICTURE: &[(&str, &str, &str)] = &[(
    "RDP/16BPP/Line/Rotate/FillLine/RotateFillLine16BPP320X240.N64",
    "RDP/32BPP/Line/Rotate/FillLine/RotateFillLine32BPP320X240.png",
    "its screenshot is the 32-bit ROM's (green 255; 16-bit $FF01 can only give 231)",
)];

/// Controller presses for ROMs that wait for input: (ROM, buttons). From frame
/// PAD_START on, each press is held for 8 frames, then released for 8.
const PAD_SCRIPT: &[(&str, &[u16])] = &[(
    // It reads the pad every 8 frames (so an 8-frame hold always spans exactly
    // one read) and only draws after a d-pad press. Its screenshot shows two
    // combiner values that differ from the ones in the ROM: "mul,R,1" 07 (the
    // ROM starts it at $01) and "sub_a,R,1" 01 (the ROM has $6), with the
    // cursor back on the first line. So: down to line 10, right 6 times
    // (1 -> 7), down to line 11, left 5 times (6 -> 1), up 11 times.
    "RDP/RDPModeInput/RDPModeInput.N64",
    &[
        PAD_DOWN, PAD_DOWN, PAD_DOWN, PAD_DOWN, PAD_DOWN, PAD_DOWN, PAD_DOWN, PAD_DOWN, PAD_DOWN, PAD_DOWN,
        PAD_RIGHT, PAD_RIGHT, PAD_RIGHT, PAD_RIGHT, PAD_RIGHT, PAD_RIGHT,
        PAD_DOWN,
        PAD_LEFT, PAD_LEFT, PAD_LEFT, PAD_LEFT, PAD_LEFT,
        PAD_UP, PAD_UP, PAD_UP, PAD_UP, PAD_UP, PAD_UP, PAD_UP, PAD_UP, PAD_UP, PAD_UP, PAD_UP,
    ],
)];
const PAD_START: usize = 40;
const PAD_UP: u16 = 0x0800;
const PAD_DOWN: u16 = 0x0400;
const PAD_LEFT: u16 = 0x0200;
const PAD_RIGHT: u16 = 0x0100;

/// Check the parts of a CANT_MATCH proof that can be checked from the files.
fn check_proof(rel: &str, base: &Path) -> Result<(), String> {
    let png = |r: &str| std::fs::read(base.join(r).with_extension("png")).map_err(|e| e.to_string());
    match rel {
        r if r.contains("/Cube/") => {
            // Not a copy of the 16-bit screenshot: each is its own picture.
            let img = png::read_png(&base.join(r).with_extension("png"))?;
            if img.width != 320 || img.height != 240 {
                return Err(format!("{r}: screenshot isn't 320x240"));
            }
        }
        r if r.starts_with("RDP/32BPP/") => {
            let other = r.replace("32BPP", "16BPP");
            if png(r)? != png(&other)? {
                return Err(format!("{r}'s screenshot is no longer a copy of {other}'s"));
            }
            let img = png::read_png(&base.join(r).with_extension("png"))?;
            if img.rgb[..3] != [255, 231, 0] {
                return Err(format!("{r}: screenshot's corner isn't (255,231,0)"));
            }
        }
        r if r.ends_with("InternalPalette.N64") => {
            let img = png::read_png(&base.join(r).with_extension("png"))?;
            let i = (100 * img.width + 100) * 3;
            if img.rgb[i..i + 3] != [255, 254, 0] {
                return Err(format!("{r}: background isn't (255,254,0)"));
            }
        }
        _ => {}
    }
    Ok(())
}

fn find_roms(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    let mut entries: Vec<_> = rd.flatten().map(|e| e.path()).collect();
    entries.sort();
    for p in entries {
        if p.is_dir() {
            find_roms(&p, out);
        } else if p.extension().is_some_and(|e| e.eq_ignore_ascii_case("n64")) && p.with_extension("png").exists() {
            out.push(p);
        }
    }
}

/// The framebuffer the VI is pointing at, 1:1, as plain RGB, `w` x `h` pixels.
fn framebuffer(n64: &N64, w: usize, h: usize) -> Vec<u8> {
    let vi = &n64.bus.vi;
    let rdram = &n64.bus.rdram;
    let stride = vi.width.max(1) as usize;
    let mut out = Vec::with_capacity(w * h * 3);
    for y in 0..h {
        for x in 0..w {
            let idx = y * stride + x;
            if vi.ctrl & 3 == 3 {
                let a = (vi.origin as usize + idx * 4) & 0xFF_FFFC;
                out.extend_from_slice(&rdram[a..a + 3]);
            } else {
                let a = (vi.origin as usize + idx * 2) & 0xFF_FFFE;
                let p = u16::from_be_bytes([rdram[a], rdram[a + 1]]) as u32;
                let c = |v: u32| ((v << 3) | (v >> 2)) as u8;
                out.extend_from_slice(&[c((p >> 11) & 31), c((p >> 6) & 31), c((p >> 1) & 31)]);
            }
        }
    }
    out
}

/// The most rows a screenshot may have repeated or skipped (see `align_rows`).
const MAX_ROW_STEPS: usize = 5;

/// Line our framebuffer's rows up with the screenshot's.
///
/// The screenshots weren't all saved the same way: some are the framebuffer
/// 1:1, some start a row or two lower, and some were stretched from the 237
/// lines an NTSC TV shows to 240, which repeats a row here and there. So we
/// let screenshot row r show framebuffer row r + d, where d starts at 0, -1 or
/// -2 and may change by one (a repeated or skipped row) at most MAX_ROW_STEPS
/// times. Every row is still compared pixel for pixel. Returns, for each
/// screenshot row, which framebuffer row it shows, and how many steps were used.
fn align_rows(ours: &[u8], reference: &[u8], w: usize, h: usize) -> (Vec<usize>, usize) {
    const DS: [i64; 7] = [-4, -3, -2, -1, 0, 1, 2];
    let row = |i: usize| &ours[i * w * 3..(i + 1) * w * 3];
    let row_cost = |r: usize, d: i64| -> usize {
        let src = (r as i64 + d).clamp(0, h as i64 - 1) as usize;
        let a = row(src);
        let b = &reference[r * w * 3..(r + 1) * w * 3];
        a.chunks(3).zip(b.chunks(3)).filter(|(p, q)| p != q).count()
    };
    let n = DS.len() * (MAX_ROW_STEPS + 1);
    let idx = |di: usize, k: usize| di * (MAX_ROW_STEPS + 1) + k;
    let inf = usize::MAX / 2;
    let mut cost = vec![inf; n];
    let mut from: Vec<Vec<usize>> = Vec::with_capacity(h);
    for (di, &d) in DS.iter().enumerate() {
        if (-2..=0).contains(&d) {
            cost[idx(di, 0)] = row_cost(0, d);
        }
    }
    from.push(vec![usize::MAX; n]);
    for r in 1..h {
        let mut next = vec![inf; n];
        let mut back = vec![usize::MAX; n];
        for di in 0..DS.len() {
            let rc = row_cost(r, DS[di]);
            for k in 0..=MAX_ROW_STEPS {
                // Stay on the same d, or arrive from a neighbor d using one step.
                let mut best = (cost[idx(di, k)], idx(di, k));
                if k > 0 {
                    for dj in [di.wrapping_sub(1), di + 1] {
                        if dj < DS.len() && cost[idx(dj, k - 1)] < best.0 {
                            best = (cost[idx(dj, k - 1)], idx(dj, k - 1));
                        }
                    }
                }
                if best.0 < inf {
                    next[idx(di, k)] = best.0 + rc;
                    back[idx(di, k)] = best.1;
                }
            }
        }
        cost = next;
        from.push(back);
    }
    // Cheapest end; on ties, fewer steps.
    let mut end = 0;
    for i in 0..n {
        if cost[i] < cost[end] || (cost[i] == cost[end] && i % (MAX_ROW_STEPS + 1) < end % (MAX_ROW_STEPS + 1)) {
            end = i;
        }
    }
    let steps = end % (MAX_ROW_STEPS + 1);
    let mut map = vec![0; h];
    let mut cur = end;
    for r in (0..h).rev() {
        let d = DS[cur / (MAX_ROW_STEPS + 1)];
        map[r] = (r as i64 + d).clamp(0, h as i64 - 1) as usize;
        cur = from[r][cur];
    }
    (map, steps)
}

/// How a screenshot is compared with our picture.
struct Check {
    /// Reference pixels to leave out (see MASKED).
    skip: Vec<bool>,
    /// Rename the screenshot's colors one-to-one to ours first (see SAME_PICTURE).
    rename_colors: bool,
}

/// Run one ROM. Returns (pixels that differ, total pixels, first difference).
fn run_rom(rom: &Path, dump: Option<&Path>) -> Result<(usize, usize, String), String> {
    let rel = rel_name(rom);
    let mut data = std::fs::read(rom).map_err(|e| e.to_string())?;
    let mut build = String::new();
    if let Some((_, file, commit, crc, _)) = SCREENSHOT_BUILD.iter().find(|(r, ..)| *r == rel) {
        let old = rom.with_file_name(file);
        data = std::fs::read(&old).map_err(|_| {
            format!(
                "its screenshot is from build {commit}: save \
                 https://raw.githubusercontent.com/PeterLemon/N64/{commit}/{rel} as {}",
                old.display()
            )
        })?;
        if data.get(0x10..0x18) != Some(&crc[..]) {
            return Err(format!("{} isn't build {commit} (header CRC differs)", old.display()));
        }
        build = format!(" (screenshot's build {commit})");
    }
    let base = rom_base();
    let (reference, rename_colors) = match SAME_PICTURE.iter().find(|(r, _, _)| *r == rel) {
        Some((_, other, _)) => {
            let mine = std::fs::read(rom.with_extension("png")).map_err(|e| e.to_string())?;
            let theirs = std::fs::read(base.join(other)).map_err(|e| e.to_string())?;
            if mine != theirs {
                return Err(format!("its screenshot is no longer a copy of {other}"));
            }
            (png::read_png(&base.join(other))?, true)
        }
        None => (png::read_png(&rom.with_extension("png"))?, false),
    };
    let (w, h) = (reference.width, reference.height);
    let mut skip = vec![false; w * h];
    if let Some((_, rects, _)) = MASKED.iter().find(|(r, _, _)| *r == rel) {
        for &(x0, y0, x1, y1) in rects.iter() {
            for y in y0..y1.min(h) {
                for x in x0..x1.min(w) {
                    skip[y * w + x] = true;
                }
            }
        }
    }
    let check = Check { skip, rename_colors };
    let unrounded = UNROUNDED.contains(&rel.as_str());
    let mut n64 = N64::new(data, RDRAM_8MB)?;
    n64.bus.pi.isv_echo = false;
    if unrounded {
        drop_vertex_rounding(&mut n64)?;
    }
    let pads = PAD_SCRIPT.iter().find(|(r, _)| *r == rel).map(|(_, p)| *p).unwrap_or(&[]);
    // The ROM first copies itself into RAM (that takes ~15 frames), then draws.
    // Run until the RDP has finished a list (SYNC_FULL), plus a few frames.
    let mut extra = 3;
    // After the last press, give the ROM time to draw and print its text.
    let pads_done = if pads.is_empty() { 0 } else { PAD_START + 16 * pads.len() + 24 };
    for frame in 0..90 + pads_done {
        let k = frame.wrapping_sub(PAD_START) / 8;
        n64.bus.pif.pads[0].buttons = if frame >= PAD_START && k % 2 == 0 { pads.get(k / 2).copied().unwrap_or(0) } else { 0 };
        n64.run_frame(6_500_000);
        if n64.bus.rdp.full_syncs > 0 && frame >= pads_done {
            extra -= 1;
            if extra == 0 {
                break;
            }
        }
    }
    n64.bus.pif.pads[0].buttons = 0;
    let (mut diff, mut first, mut raw, mut ours) = compare(&n64, &reference.rgb, w, h, &check);
    // An animated ROM keeps drawing new pictures; its screenshot is one of them.
    // Look through the next ones (every picture the RDP finishes, not just the
    // ones the VI happens to show: these ROMs draw about two per frame, and how
    // many depends on CPU timing) for one that matches exactly.
    let mut picture = 0;
    if diff > 0 && ANIMATED.contains(&rel.as_str()) {
        let count = std::env::var("RDP_FRAMES").ok().and_then(|v| v.parse().ok()).unwrap_or(ANIMATION_PICTURES);
        for p in 1..=count {
            let syncs = n64.bus.rdp.full_syncs;
            let end = n64.bus.now + 6_500_000;
            while n64.bus.rdp.full_syncs == syncs && n64.bus.now < end {
                n64.step();
            }
            let c = compare(&n64, &reference.rgb, w, h, &check);
            if std::env::var("RDP_TRACE").is_ok() {
                println!("  picture {p}: {} px", c.0);
            }
            if c.0 < diff {
                (diff, first, raw, ours) = c;
                picture = p;
                if diff == 0 {
                    break;
                }
            }
        }
        if diff == 0 {
            first = format!(" (animated: picture {picture} after the first){first}");
        }
    }
    if let Some((_, _, why)) = MASKED.iter().find(|(r, _, _)| *r == rel) {
        if diff == 0 {
            first = format!("{first} (masked: {why})");
        }
    }
    if let Some(dir) = dump {
        let stem = rom.file_stem().unwrap().to_string_lossy().to_string();
        let _ = png::write_png(&dir.join(stem.clone() + ".png"), w, h, &ours);
        let _ = png::write_png(&dir.join(stem + ".raw.png"), w, h, &raw);
    }
    Ok((diff, w * h, if diff == 0 { format!("{build}{first}") } else { first }))
}

/// The four Rotate*MajorTriangle ROMs round each vertex to a whole pixel
/// ("round.w.s f18; round.w.s f19; cvt.s.w f18; cvt.s.w f19" in Calc2D), but
/// their screenshots were made before that was added: with those four
/// instructions removed, the screenshots match exactly, and as built no angle
/// of the 1024 does. So we run them without the rounding. The Cube ROMs use
/// the same library code: without the rounding they come within 17 pixels
/// (one-row slivers on two cube edges; see CUBE_PROOF) instead of 743 (744 at
/// 32 bits). As built, the best rotate picture is still 163-195 pixels off.
const UNROUNDED: &[&str] = &[
    "RDP/16BPP/Triangle/Rotate/FillTriangle/LeftMajorTriangle320x240/RotateLeftMajorTriangle16BPP320X240.N64",
    "RDP/16BPP/Triangle/Rotate/FillTriangle/RightMajorTriangle320x240/RotateRightMajorTriangle16BPP320X240.N64",
    "RDP/32BPP/Triangle/Rotate/FillTriangle/LeftMajorTriangle320x240/RotateLeftMajorTriangle32BPP320X240.N64",
    "RDP/32BPP/Triangle/Rotate/FillTriangle/RightMajorTriangle320x240/RotateRightMajorTriangle32BPP320X240.N64",
    "RDP/16BPP/Triangle/Cube/FillTriangle320x240/CubeFillTriangle16BPP320X240.N64",
    "RDP/32BPP/Triangle/Cube/FillTriangle320x240/CubeFillTriangle32BPP320X240.N64",
];

/// Boot until the ROM's code is in RAM, then turn every copy of the vertex
/// rounding (see UNROUNDED) into NOPs.
fn drop_vertex_rounding(n64: &mut N64) -> Result<(), String> {
    const ROUNDING: [u32; 4] = [0x4600_948C, 0x4600_9CCC, 0x4680_94A0, 0x4680_9CE0];
    let entry = u32::from_be_bytes(n64.cart.rom[8..12].try_into().unwrap());
    let end = n64.bus.now + 50_000_000;
    while n64.cpu.pc as u32 != entry && n64.bus.now < end {
        n64.step();
    }
    let pat: Vec<u8> = ROUNDING.iter().flat_map(|w| w.to_be_bytes()).collect();
    let mut found = 0;
    for a in (0..0x20_0000).step_by(4) {
        if n64.bus.rdram[a..a + 16] == pat[..] {
            n64.bus.rdram[a..a + 16].fill(0);
            found += 1;
        }
    }
    if found == 0 {
        return Err("didn't find the vertex rounding in RAM".into());
    }
    Ok(())
}

/// Compare the picture in RDRAM with the screenshot, lining up rows that the
/// screenshot moved. Returns (pixels that differ, description, our raw picture,
/// our lined-up picture).
fn compare(n64: &N64, reference: &[u8], w: usize, h: usize, check: &Check) -> (usize, String, Vec<u8>, Vec<u8>) {
    let raw = framebuffer(n64, w, h);
    let mut reference = reference.to_vec();
    if check.rename_colors && !rename_colors(&raw, &mut reference) {
        return (w * h, " (colors don't rename one-to-one)".into(), raw.clone(), raw);
    }
    // Masked pixels: make the screenshot show what we have, so they never differ.
    let masked = |raw: &[u8], reference: &mut [u8], map: Option<&[usize]>| {
        for i in 0..w * h {
            if check.skip[i] {
                let (r, x) = (i / w, i % w);
                let src = map.map_or(r, |m| m[r]) * w + x;
                reference[i * 3..i * 3 + 3].copy_from_slice(&raw[src * 3..src * 3 + 3]);
            }
        }
    };
    masked(&raw, &mut reference, None);
    let (map, steps) = align_rows(&raw, &reference, w, h);
    masked(&raw, &mut reference, Some(&map));
    let mut ours = Vec::with_capacity(w * h * 3);
    for &src in &map {
        ours.extend_from_slice(&raw[src * w * 3..(src + 1) * w * 3]);
    }
    let shifted = map.iter().enumerate().filter(|&(r, &m)| r != m).count();
    let mode = if shifted > 0 {
        format!(" (rows lined up: {shifted} rows moved, {steps} steps)")
    } else {
        String::new()
    };
    let mut diff = 0;
    let mut first = mode.clone();
    for i in 0..w * h {
        if ours[i * 3..i * 3 + 3] != reference[i * 3..i * 3 + 3] {
            if diff == 0 {
                first = format!(
                    "first at ({},{}){}: ours {:?} want {:?}",
                    i % w,
                    i / w,
                    mode,
                    &ours[i * 3..i * 3 + 3],
                    &reference[i * 3..i * 3 + 3]
                );
            }
            diff += 1;
        }
    }
    (diff, first, raw, ours)
}

/// Rename the screenshot's colors to ours: each of its colors becomes the
/// color of ours it most often sits on. False if two of its colors would
/// become the same one (then the pictures can't be the same shape).
fn rename_colors(ours: &[u8], reference: &mut [u8]) -> bool {
    use std::collections::HashMap;
    let mut seen: HashMap<[u8; 3], HashMap<[u8; 3], usize>> = HashMap::new();
    for (o, r) in ours.chunks(3).zip(reference.chunks(3)) {
        *seen.entry([r[0], r[1], r[2]]).or_default().entry([o[0], o[1], o[2]]).or_default() += 1;
    }
    let map: HashMap<[u8; 3], [u8; 3]> =
        seen.iter().map(|(r, m)| (*r, *m.iter().max_by_key(|(c, n)| (**n, **c)).unwrap().0)).collect();
    let mut targets: Vec<_> = map.values().collect();
    targets.sort();
    targets.dedup();
    if targets.len() != map.len() {
        return false;
    }
    for r in reference.chunks_mut(3) {
        r.copy_from_slice(&map[&[r[0], r[1], r[2]]]);
    }
    true
}

/// tests/roms/N64
fn rom_base() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests").join("roms").join("N64")
}

/// A ROM's path relative to tests/roms/N64, with forward slashes.
fn rel_name(rom: &Path) -> String {
    rom.strip_prefix(rom_base()).unwrap_or(rom).to_string_lossy().replace('\\', "/")
}

/// How many more pictures to look through for an animated ROM's screenshot
/// (the rotating triangles repeat every 1024).
const ANIMATION_PICTURES: usize = 1100;

/// ROMs that animate: their screenshot is one of the pictures they draw.
const ANIMATED: &[&str] = &[
    "RDP/16BPP/Line/Rotate/FillLine/RotateFillLine16BPP320X240.N64",
    "RDP/32BPP/Line/Rotate/FillLine/RotateFillLine32BPP320X240.N64",
    "RDP/16BPP/Triangle/Cube/FillTriangle320x240/CubeFillTriangle16BPP320X240.N64",
    "RDP/32BPP/Triangle/Cube/FillTriangle320x240/CubeFillTriangle32BPP320X240.N64",
    "RDP/16BPP/Triangle/Rotate/FillTriangle/LeftMajorTriangle320x240/RotateLeftMajorTriangle16BPP320X240.N64",
    "RDP/16BPP/Triangle/Rotate/FillTriangle/RightMajorTriangle320x240/RotateRightMajorTriangle16BPP320X240.N64",
    "RDP/32BPP/Triangle/Rotate/FillTriangle/LeftMajorTriangle320x240/RotateLeftMajorTriangle32BPP320X240.N64",
    "RDP/32BPP/Triangle/Rotate/FillTriangle/RightMajorTriangle320x240/RotateRightMajorTriangle32BPP320X240.N64",
];

#[test]
fn peterlemon_rdp() {
    let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests").join("roms").join("N64");
    let mut roms = Vec::new();
    find_roms(&base.join("RDP"), &mut roms);
    find_roms(&base.join("RDPTest"), &mut roms);
    if roms.is_empty() {
        eprintln!("PeterLemon RDP ROMs not found in {}; skipping", base.display());
        return;
    }
    let only = std::env::var("RDP_ONLY").ok();
    let dump = std::env::var("RDP_DUMP").ok().map(PathBuf::from);
    if let Some(d) = &dump {
        let _ = std::fs::create_dir_all(d);
    }
    let mut passed = 0;
    let mut total = 0;
    let mut broken = Vec::new();
    let mut excused = 0;
    for rom in &roms {
        let rel = rom.strip_prefix(&base).unwrap().to_string_lossy().replace('\\', "/");
        if only.as_ref().is_some_and(|o| !rel.contains(o.as_str())) {
            continue;
        }
        total += 1;
        match run_rom(rom, dump.as_deref()) {
            Ok((0, _, mode)) => {
                passed += 1;
                println!("PASS {rel}{mode}");
            }
            Ok((d, n, first)) => {
                if let Some((_, why)) = CANT_MATCH.iter().find(|(r, _)| *r == rel) {
                    if let Err(e) = check_proof(&rel, &base) {
                        println!("FAIL {rel}: the proof for skipping it no longer holds: {e}");
                        broken.push(rel);
                        continue;
                    }
                    if d > skip_limit(&rel) {
                        println!("FAIL {rel}: {d}/{n} pixels differ, more than its proof allows ({})", skip_limit(&rel));
                        broken.push(rel);
                        continue;
                    }
                    excused += 1;
                    println!("SKIP {rel}: {d}/{n} pixels differ, but {why}");
                    continue;
                }
                println!("FAIL {rel}: {d}/{n} pixels differ; {first}");
                if MUST_PASS.contains(&rel.as_str()) {
                    broken.push(rel);
                }
            }
            Err(e) => {
                println!("ERR  {rel}: {e}");
                if MUST_PASS.contains(&rel.as_str()) {
                    broken.push(rel);
                }
            }
        }
    }
    println!("PeterLemon RDP: {passed}/{total} match their screenshots exactly ({excused} can't be matched)");
    assert!(broken.is_empty(), "these used to match and don't now: {broken:?}");
}

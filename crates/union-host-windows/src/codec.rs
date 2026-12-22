//! Portable decisions only. Test byte arrays are synthetic, never hardware evidence.

pub const MAX_FRAME_BYTES: usize = 128 * 1024 * 1024;
pub const MAX_ENCODED_BYTES: usize = 32 * 1024 * 1024;
pub const MAX_CONFIG_BYTES: usize = 64 * 1024;
pub const MAX_ENCODED_BUFFERS: usize = 1024;

/// Length decisions only: no payload allocation, native calls or buffer locks.
pub struct EncodedSamplePreflight {
    advertised_total: usize,
    remaining_buffers: usize,
    bytes: usize,
}

impl EncodedSamplePreflight {
    pub fn validate_buffer_count(count: usize) -> Result<(), &'static str> {
        if !(1..=MAX_ENCODED_BUFFERS).contains(&count) {
            return Err("empty or excessive encoded output buffer count");
        }
        Ok(())
    }

    pub fn new(advertised_total: usize, count: usize) -> Result<Self, &'static str> {
        Self::validate_buffer_count(count)?;
        if advertised_total == 0 || advertised_total > MAX_ENCODED_BYTES {
            return Err("empty or oversized encoded sample total length");
        }
        Ok(Self {
            advertised_total,
            remaining_buffers: count,
            bytes: 0,
        })
    }

    pub fn add_buffer(&mut self, length: usize) -> Result<(), &'static str> {
        let remaining = self
            .remaining_buffers
            .checked_sub(1)
            .ok_or("more encoded buffers than advertised")?;
        if length > MAX_ENCODED_BYTES {
            return Err("oversized encoded output buffer length");
        }
        let bytes = self
            .bytes
            .checked_add(length)
            .ok_or("encoded size overflow")?;
        if bytes > MAX_ENCODED_BYTES || bytes > self.advertised_total {
            return Err("encoded buffers exceed byte limit or advertised total");
        }
        self.bytes = bytes;
        self.remaining_buffers = remaining;
        Ok(())
    }

    pub fn finish(self) -> Result<usize, &'static str> {
        // Empty component buffers are allowed, but the complete payload is not.
        if self.remaining_buffers != 0 || self.bytes != self.advertised_total {
            return Err("encoded buffer lengths/count disagree with sample");
        }
        Ok(self.bytes)
    }
}

/// A checked BGRA8 layout. Pitch describes spacing, not initialized padding.
#[derive(Clone, Copy)]
pub struct BgraLayout {
    width: usize,
    height: usize,
    row_bytes: usize,
    pitch: usize,
}

impl BgraLayout {
    pub fn packed(width: u32, height: u32) -> Result<Self, &'static str> {
        let (width, height) = (width as usize, height as usize);
        if !(2..=8192).contains(&width)
            || !(2..=8192).contains(&height)
            || width % 2 != 0
            || height % 2 != 0
        {
            return Err("probe requires even dimensions from 2 through 8192");
        }
        let row_bytes = width.checked_mul(4).ok_or("BGRA row size overflow")?;
        Self {
            width,
            height,
            row_bytes,
            pitch: row_bytes,
        }
        .with_pitch(row_bytes)
    }

    pub fn with_pitch(mut self, pitch: usize) -> Result<Self, &'static str> {
        let extent = pitch
            .checked_mul(self.height)
            .ok_or("mapped size overflow")?;
        if pitch < self.row_bytes || extent > MAX_FRAME_BYTES || extent > isize::MAX as usize {
            return Err("invalid pitch or mapping exceeds 128 MiB probe limit");
        }
        self.pitch = pitch;
        Ok(self)
    }

    pub fn nv12_len(self) -> usize {
        // Both dimensions are even, checked and bounded at construction.
        self.width * self.height * 3 / 2
    }

    pub fn active_row(self, index: usize) -> Option<std::ops::Range<usize>> {
        // The layout check bounds both the offset and end by pitch*height.
        (index < self.height).then(|| {
            let start = index * self.pitch;
            start..start + self.row_bytes
        })
    }
}

#[cfg(test)]
pub fn bgra_to_nv12(
    bgra: &[u8],
    width: u32,
    height: u32,
    pitch: usize,
) -> Result<Vec<u8>, &'static str> {
    let layout = BgraLayout::packed(width, height)?.with_pitch(pitch)?;
    bgra_rows_to_nv12(layout, |index| bgra.get(layout.active_row(index)?))
}

/// PROBE ONLY: active BGRA8 rows -> tightly packed NV12, BT.709 limited range.
/// No scaling, cropping, odd-dimension padding or performance claims.
pub fn bgra_rows_to_nv12<'a>(
    layout: BgraLayout,
    row: impl FnMut(usize) -> Option<&'a [u8]>,
) -> Result<Vec<u8>, &'static str> {
    let mut nv12 = vec![0; layout.nv12_len()];
    convert_rows(layout, row, &mut nv12, std::convert::identity)?;
    Ok(nv12)
}

/// Write every Y and interleaved UV byte, including when the destination is
/// uninitialized MF storage. On error the caller must discard the entire input.
pub fn write_nv12<'a>(
    layout: BgraLayout,
    row: impl FnMut(usize) -> Option<&'a [u8]>,
    nv12: &mut [std::mem::MaybeUninit<u8>],
) -> Result<(), &'static str> {
    convert_rows(layout, row, nv12, std::mem::MaybeUninit::new)
}

fn convert_rows<'a, B>(
    layout: BgraLayout,
    mut row: impl FnMut(usize) -> Option<&'a [u8]>,
    nv12: &mut [B],
    byte: impl Fn(u8) -> B,
) -> Result<(), &'static str> {
    if nv12.len() != layout.nv12_len() {
        return Err("wrong NV12 destination length");
    }
    let (w, h) = (layout.width, layout.height);
    let mut active_row = |index| {
        row(index)
            .filter(|bytes| bytes.len() == layout.row_bytes)
            .ok_or("missing or incorrectly sized active BGRA row")
    };
    let (luma, uv) = nv12.split_at_mut(w * h);
    // Use arithmetic shift, not truncation toward zero, for signed chroma.
    let chroma = |value: i32| -> u8 { (((value + 131_072) >> 18) + 128).clamp(16, 240) as u8 };
    for y in (0..h).step_by(2) {
        let rows = [active_row(y)?, active_row(y + 1)?];
        for (dy, row) in rows.iter().enumerate() {
            let start = (y + dy) * w;
            for (out, p) in luma[start..start + w].iter_mut().zip(row.chunks_exact(4)) {
                let value = 11966 * p[2] as i32 + 40254 * p[1] as i32 + 4064 * p[0] as i32;
                *out = byte((((value + 32768) >> 16) + 16) as u8);
            }
        }
        let start = (y / 2) * w;
        for ((pair, a), b) in uv[start..start + w]
            .chunks_exact_mut(2)
            .zip(rows[0].chunks_exact(8))
            .zip(rows[1].chunks_exact(8))
        {
            let sum = |i: usize| a[i] as i32 + a[i + 4] as i32 + b[i] as i32 + b[i + 4] as i32;
            let (r, g, b) = (sum(2), sum(1), sum(0));
            pair[0] = byte(chroma(-6596 * r - 22189 * g + 28785 * b));
            pair[1] = byte(chroma(28785 * r - 26145 * g - 2640 * b));
        }
    }
    Ok(())
}

#[derive(Debug)]
pub struct ParsedH264<'a> {
    pub layout: &'static str,
    pub nals: Vec<&'a [u8]>,
    pub nal_types: Vec<u8>,
    pub sps: Vec<Vec<u8>>,
    pub pps: Vec<Vec<u8>>,
    pub first_idr: Option<&'a [u8]>,
}

#[derive(Debug, Default)]
pub struct CodecConfig {
    pub length_size: Option<usize>,
    pub sps: Vec<Vec<u8>>,
    pub pps: Vec<Vec<u8>>,
}

fn checked_config_bytes(total: usize, additional: usize) -> Result<usize, &'static str> {
    total
        .checked_add(additional)
        .filter(|&bytes| bytes <= MAX_CONFIG_BYTES)
        .ok_or("oversized codec configuration")
}

impl CodecConfig {
    /// Preserve the existing group-replacement policy, validating the retained
    /// and incoming groups together before changing either group.
    pub fn update_parameter_sets(
        &mut self,
        sps: Vec<Vec<u8>>,
        pps: Vec<Vec<u8>>,
    ) -> Result<(), &'static str> {
        let next_sps = if sps.is_empty() { &self.sps } else { &sps };
        let next_pps = if pps.is_empty() { &self.pps } else { &pps };
        next_sps
            .iter()
            .chain(next_pps)
            .try_fold(0, |total, nal| checked_config_bytes(total, nal.len()))?;
        if !sps.is_empty() {
            self.sps = sps;
        }
        if !pps.is_empty() {
            self.pps = pps;
        }
        Ok(())
    }
}

fn prefix(bytes: &[u8], at: usize) -> Option<usize> {
    if bytes.get(at..at + 4) == Some(&[0, 0, 0, 1]) {
        Some(4)
    } else if bytes.get(at..at + 3) == Some(&[0, 0, 1]) {
        Some(3)
    } else {
        None
    }
}

pub fn parse_h264(
    bytes: &[u8],
    length_size: Option<usize>,
) -> Result<ParsedH264<'_>, &'static str> {
    if bytes.is_empty() || bytes.len() > MAX_ENCODED_BYTES {
        return Err("empty or oversized H.264 payload");
    }
    let mut nals = Vec::new();
    let layout;
    if let Some(size) = length_size {
        if ![1, 2, 4].contains(&size) {
            return Err("unsupported AVCC NAL length size");
        }
        layout = "avcc";
        let mut at = 0;
        while at < bytes.len() {
            let end = at.checked_add(size).ok_or("NAL offset overflow")?;
            let header = bytes.get(at..end).ok_or("truncated AVCC length")?;
            let len = header.iter().fold(0usize, |n, b| (n << 8) | *b as usize);
            at = end;
            let end = at.checked_add(len).ok_or("NAL size overflow")?;
            if len == 0 {
                return Err("empty NAL");
            }
            if nals.len() >= 1024 {
                return Err("excessive NAL count");
            }
            nals.push(bytes.get(at..end).ok_or("truncated AVCC NAL")?);
            at = end;
        }
    } else {
        layout = "annex_b";
        let mut at = prefix(bytes, 0).ok_or("no Annex B prefix and no AVCC configuration")?;
        loop {
            let mut end = at;
            while end < bytes.len() && prefix(bytes, end).is_none() {
                end += 1;
            }
            let next = if end < bytes.len() {
                prefix(bytes, end).map(|p| end + p)
            } else {
                None
            };
            // Annex B permits trailing_zero_8bits between/after NAL units.
            let mut nal_end = end;
            while nal_end > at && bytes[nal_end - 1] == 0 {
                nal_end -= 1;
            }
            if nal_end == at {
                return Err("empty Annex B NAL");
            }
            if nals.len() >= 1024 {
                return Err("excessive NAL count");
            }
            nals.push(&bytes[at..nal_end]);
            match next {
                Some(n) => at = n,
                None => break,
            }
        }
    }
    // Both layouts retain borrowed NAL slices. Validate the entire aggregate
    // before copying any in-band SPS/PPS into owned configuration storage.
    let mut config_bytes = 0;
    for nal in &nals {
        let kind = nal[0] & 31;
        if nal.len() < 2
            || (kind == 7 && nal.len() < 4)
            || nal[0] & 128 != 0
            || !(1..=23).contains(&kind)
        {
            return Err("invalid or incomplete H.264 NAL header");
        }
        if matches!(kind, 7 | 8) {
            config_bytes = checked_config_bytes(config_bytes, nal.len())?;
        }
    }
    let mut parsed = ParsedH264 {
        layout,
        nals: Vec::new(),
        nal_types: Vec::new(),
        sps: Vec::new(),
        pps: Vec::new(),
        first_idr: None,
    };
    for &nal in &nals {
        let kind = nal[0] & 31;
        parsed.nal_types.push(kind);
        if kind == 7 {
            parsed.sps.push(nal.to_vec());
        }
        if kind == 8 {
            parsed.pps.push(nal.to_vec());
        }
        if kind == 5 && parsed.first_idr.is_none() {
            parsed.first_idr = Some(nal);
        }
    }
    parsed.nals = nals;
    Ok(parsed)
}

pub fn parse_config(bytes: &[u8]) -> Result<CodecConfig, &'static str> {
    checked_config_bytes(0, bytes.len())?;
    let mut config = CodecConfig::default();
    if bytes.first() == Some(&1) {
        if bytes.len() < 7 || bytes[4] & 0xfc != 0xfc || bytes[5] & 0xe0 != 0xe0 {
            return Err("invalid avcC header");
        }
        let size = (bytes[4] & 3) as usize + 1;
        if size == 3 {
            return Err("reserved avcC NAL size");
        }
        config.length_size = Some(size);
        let mut at = 6;
        for group in 0..2 {
            let count = if group == 0 {
                bytes[5] & 31
            } else {
                let value = *bytes.get(at).ok_or("missing PPS count")?;
                at += 1;
                value
            };
            for _ in 0..count {
                let len_bytes = bytes.get(at..at + 2).ok_or("truncated avcC NAL size")?;
                let len = u16::from_be_bytes([len_bytes[0], len_bytes[1]]) as usize;
                at += 2;
                let nal = bytes.get(at..at + len).ok_or("truncated avcC NAL")?;
                if nal.is_empty()
                    || nal[0] & 128 != 0
                    || nal[0] & 31 != if group == 0 { 7 } else { 8 }
                {
                    return Err("wrong configuration NAL type");
                }
                if group == 0 {
                    config.sps.push(nal.to_vec());
                } else {
                    config.pps.push(nal.to_vec());
                }
                at += len;
            }
        }
        // This baseline-profile probe does not silently ignore avcC extensions.
        if at != bytes.len() {
            return Err("unsupported trailing avcC extension");
        }
    } else {
        let parsed = parse_h264(bytes, None)?;
        config.sps = parsed.sps;
        config.pps = parsed.pps;
    }
    if config.sps.is_empty()
        || config.pps.is_empty()
        || config.sps.iter().any(|sps| sps.len() < 4)
        || config.pps.iter().any(|pps| pps.len() < 2)
    {
        return Err("configuration lacks complete SPS or PPS headers");
    }
    Ok(config)
}

#[derive(Default)]
pub struct EncodeState {
    pending_input: u32,
    accepted: bool,
    draining: bool,
    drained: bool,
    outputs: u32,
}
impl EncodeState {
    pub fn need_input(&mut self) -> Result<(), &'static str> {
        if self.draining || self.drained || self.pending_input >= 64 {
            return Err("unexpected/excessive NeedInput");
        }
        self.pending_input += 1;
        Ok(())
    }
    pub fn accept_input(&mut self) -> Result<(), &'static str> {
        if self.accepted || self.pending_input == 0 || self.draining {
            return Err("input without matching NeedInput or duplicate one-frame input");
        }
        self.pending_input -= 1;
        self.accepted = true;
        Ok(())
    }
    pub fn begin_drain(&mut self) -> Result<(), &'static str> {
        if !self.accepted || self.draining || self.drained {
            return Err("unexpected drain");
        }
        self.draining = true;
        self.pending_input = 0;
        Ok(())
    }
    pub fn have_output(&mut self) -> Result<(), &'static str> {
        if !self.accepted || self.drained {
            return Err("output before input or after DrainComplete");
        }
        self.outputs += 1;
        Ok(())
    }
    pub fn drain_complete(&mut self) -> Result<(), &'static str> {
        if !self.draining || self.drained {
            return Err("unexpected DrainComplete");
        }
        self.drained = true;
        Ok(())
    }
    pub fn complete(&self) -> bool {
        self.accepted && self.drained && self.outputs > 0
    }
}

const SURFACE_QUALCOMM_H264_CLSID: u128 = 0x7790_EE16_08E3_426D_AADA_F967_7430_8EA1;
const SURFACE_QUALCOMM_HEVC_CLSID: u128 = 0x5AAF_FE75_4EA4_424C_89E3_4A1E_3F9A_570D;

pub fn validate_need_input_stream(
    encoder_clsid: u128,
    input_count: u32,
    negotiated_id: u32,
    advertised_id: Option<u32>,
) -> Result<(), &'static str> {
    match advertised_id {
        Some(id) if id == negotiated_id => Ok(()),
        Some(_) => Err("NeedInput stream ID mismatch"),
        // The Surface Qualcomm family can omit the required ID. Only the
        // uniquely negotiated input of a known hardware transform is safe.
        None if input_count == 1
            && matches!(
                encoder_clsid,
                SURFACE_QUALCOMM_H264_CLSID | SURFACE_QUALCOMM_HEVC_CLSID
            ) =>
        {
            Ok(())
        }
        None => Err("NeedInput missing required input stream ID"),
    }
}

pub const CAMERA_RECORD_VALUE: u32 = 5;

#[derive(Clone, Copy)]
pub enum CameraRecordReadback {
    Ui4(u32),
    OtherType(u16),
}

pub fn require_camera_s_ok(operation: &str, status: i32) -> Result<(), String> {
    if status == 0 {
        Ok(())
    } else {
        Err(format!(
            "{operation} [CODECAPI_AVScenarioInfo]: expected S_OK, got 0x{:08X}",
            status as u32
        ))
    }
}

pub fn validate_camera_record_readback(value: CameraRecordReadback) -> Result<(), String> {
    let returned = match value {
        CameraRecordReadback::Ui4(CAMERA_RECORD_VALUE) => return Ok(()),
        CameraRecordReadback::Ui4(value) => format!("VT_UI4 {value}"),
        CameraRecordReadback::OtherType(tag) => format!("VARTYPE {tag}"),
    };
    Err(format!(
        "ICodecAPI::GetValue [CODECAPI_AVScenarioInfo]: expected VT_UI4 {CAMERA_RECORD_VALUE} (CameraRecord), got {returned}"
    ))
}

#[derive(Clone, Copy)]
pub enum Scenario {
    Default,
    LiveH264,
    LiveHevc,
    Benchmark(union_core::codec_bench::Codec),
}

impl Scenario {
    pub fn camera_record(self, clsid: u128) -> bool {
        use union_core::codec_bench::Codec;
        match self {
            Self::Default => false,
            Self::LiveH264 | Self::Benchmark(Codec::H264) => clsid == SURFACE_QUALCOMM_H264_CLSID,
            Self::LiveHevc | Self::Benchmark(Codec::Hevc | Codec::Main10) => {
                clsid == SURFACE_QUALCOMM_HEVC_CLSID
            }
        }
    }
}

/// Called after async unlock. Require exact, typed readback and cleanup
/// after negotiating media types, before starting a targeted encoder.
pub fn start_stream_encoder<T, P, E>(
    encoder: &mut T,
    scenario: Scenario,
    activated_clsid: u128,
    set_camera: impl FnOnce(&mut T) -> Result<P, E>,
    set_types: impl FnOnce(&mut T) -> Result<(), E>,
    verify_camera: impl FnOnce(&mut T, P) -> Result<(), E>,
    start: impl FnOnce(&mut T, bool) -> Result<(), E>,
) -> Result<(), E> {
    let camera = if scenario.camera_record(activated_clsid) {
        Some(set_camera(encoder)?)
    } else {
        None
    };
    set_types(encoder)?;
    let verified = if let Some(camera) = camera {
        verify_camera(encoder, camera)?;
        true
    } else {
        false
    };
    start(encoder, verified)
}

const SHUTDOWN_BUDGET: std::time::Duration = std::time::Duration::from_millis(250);

pub enum EncoderShutdownStatus {
    Initiated,
    Completed,
    Unexpected(i32),
}

pub fn wait_for_encoder_shutdown(
    mut status: impl FnMut() -> Result<EncoderShutdownStatus, String>,
    mut elapsed: impl FnMut() -> std::time::Duration,
    mut pause: impl FnMut(std::time::Duration),
) -> Result<(), String> {
    let poll_interval = std::time::Duration::from_millis(5);
    while elapsed() < SHUTDOWN_BUDGET {
        match status()? {
            EncoderShutdownStatus::Completed if elapsed() < SHUTDOWN_BUDGET => return Ok(()),
            EncoderShutdownStatus::Completed => break,
            EncoderShutdownStatus::Initiated => {
                let remaining = SHUTDOWN_BUDGET.saturating_sub(elapsed());
                if remaining.is_zero() {
                    break;
                }
                pause(remaining.min(poll_interval));
            }
            EncoderShutdownStatus::Unexpected(value) => {
                return Err(format!(
                    "IMFShutdown.GetShutdownStatus: unexpected MFSHUTDOWN_STATUS({value})"
                ));
            }
        }
    }
    Err(format!(
        "IMFShutdown.GetShutdownStatus: MFSHUTDOWN_COMPLETED not verified before {} ms deadline",
        SHUTDOWN_BUDGET.as_millis()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct CameraRecordDouble {
        steps: Vec<&'static str>,
        fail_at: Option<(&'static str, i32)>,
        value: Option<CameraRecordReadback>,
        streaming: Option<bool>,
    }

    impl CameraRecordDouble {
        fn call(&mut self, step: &'static str) -> Result<(), String> {
            self.steps.push(step);
            let status = self
                .fail_at
                .filter(|&(operation, _)| operation == step)
                .map_or(0, |(_, status)| status);
            require_camera_s_ok(step, status)
        }

        fn start(&mut self, scenario: Scenario, clsid: u128) -> Result<(), String> {
            start_stream_encoder(
                self,
                scenario,
                clsid,
                |encoder| {
                    for step in [
                        "QueryInterface(ICodecAPI)",
                        "IsSupported",
                        "IsModifiable",
                        "SetValue",
                    ] {
                        encoder.call(step)?;
                    }
                    Ok(())
                },
                |encoder| {
                    encoder.steps.push("media types");
                    Ok(())
                },
                |encoder, ()| {
                    encoder.call("GetValue")?;
                    let value = encoder.value.take().unwrap_or(CameraRecordReadback::Ui4(5));
                    encoder.call("VariantClear")?;
                    validate_camera_record_readback(value)
                },
                |encoder, verified| {
                    encoder.steps.push("streaming");
                    encoder.streaming = Some(verified);
                    Ok(())
                },
            )
        }
    }

    const EXACT_SURFACE: u128 = 0x7790_EE16_08E3_426D_AADA_F967_7430_8EA1;

    #[test]
    fn camera_record_only_targets_live_exact_surface_and_verifies_before_streaming() {
        for (mode, clsid) in [
            (Scenario::Default, EXACT_SURFACE),
            (Scenario::LiveH264, EXACT_SURFACE ^ 1),
            (Scenario::LiveH264, SURFACE_QUALCOMM_HEVC_CLSID),
        ] {
            let mut other = CameraRecordDouble::default();
            assert_eq!(other.start(mode, clsid), Ok(()));
            assert_eq!(other.steps, ["media types", "streaming"]);
            assert_eq!(other.streaming, Some(false));
        }
        let mut surface = CameraRecordDouble::default();
        assert_eq!(surface.start(Scenario::LiveH264, EXACT_SURFACE), Ok(()));
        assert_eq!(
            surface.steps,
            [
                "QueryInterface(ICodecAPI)",
                "IsSupported",
                "IsModifiable",
                "SetValue",
                "media types",
                "GetValue",
                "VariantClear",
                "streaming"
            ]
        );
        assert_eq!(surface.streaming, Some(true));
    }

    #[test]
    fn benchmark_uses_verified_camera_record_for_matching_qualcomm_encoders_only() {
        use union_core::codec_bench::Codec;
        let hevc = 0x5AAF_FE75_4EA4_424C_89E3_4A1E_3F9A_570D;
        for (codec, matching, wrong) in [
            (Codec::H264, EXACT_SURFACE, hevc),
            (Codec::Hevc, hevc, EXACT_SURFACE),
            (Codec::Main10, hevc, EXACT_SURFACE),
        ] {
            let scenario = Scenario::Benchmark(codec);
            for id in [wrong, matching ^ 1] {
                let mut other = CameraRecordDouble::default();
                other.start(scenario, id).unwrap();
                assert_eq!(other.streaming, Some(false));
            }
            let mut surface = CameraRecordDouble::default();
            surface.start(scenario, matching).unwrap();
            assert_eq!(surface.streaming, Some(true));
            let mut mismatch = CameraRecordDouble {
                value: Some(CameraRecordReadback::Ui4(0)),
                ..Default::default()
            };
            assert!(mismatch.start(scenario, matching).is_err());
            assert_eq!(mismatch.streaming, None);
        }
    }

    #[test]
    fn camera_record_rejects_non_s_ok_at_every_required_call() {
        assert!(
            require_camera_s_ok("SetValue", 1).is_err(),
            "S_FALSE is not success"
        );
        let steps = [
            "QueryInterface(ICodecAPI)",
            "IsSupported",
            "IsModifiable",
            "SetValue",
            "media types",
            "GetValue",
            "VariantClear",
        ];
        for (index, &step) in steps
            .iter()
            .enumerate()
            .filter(|&(_, step)| *step != "media types")
        {
            for status in [1, 2, i32::MIN] {
                let mut surface = CameraRecordDouble {
                    fail_at: Some((step, status)),
                    ..Default::default()
                };
                let error = surface
                    .start(Scenario::LiveH264, EXACT_SURFACE)
                    .unwrap_err();
                assert!(error.contains(step), "{error}");
                assert!(
                    error.contains(&format!("0x{:08X}", status as u32)),
                    "{error}"
                );
                assert_eq!(surface.steps, steps[..=index]);
                assert_eq!(surface.streaming, None);
            }
        }
    }

    #[test]
    fn camera_record_rejects_wrong_type_and_value_after_clearing_owned_readback() {
        for (value, rejected) in [
            (CameraRecordReadback::OtherType(3), "VARTYPE 3"),
            (CameraRecordReadback::Ui4(4), "VT_UI4 4"),
        ] {
            assert!(
                validate_camera_record_readback(value).is_err(),
                "unverified readback: {rejected}"
            );
            let mut surface = CameraRecordDouble {
                value: Some(value),
                ..Default::default()
            };
            let error = surface
                .start(Scenario::LiveH264, EXACT_SURFACE)
                .unwrap_err();
            assert!(error.contains("GetValue"), "{error}");
            assert!(error.contains(rejected), "{error}");
            assert!(surface.steps.ends_with(&["GetValue", "VariantClear"]));
            assert_eq!(surface.streaming, None);
        }
    }

    #[test]
    fn live_hevc_scenario_and_missing_input_id_require_exact_hardware() {
        let id = SURFACE_QUALCOMM_HEVC_CLSID;
        let mut mft = CameraRecordDouble::default();
        mft.start(Scenario::LiveHevc, id).unwrap();
        assert_eq!(mft.streaming, Some(true));
        assert!(!Scenario::LiveHevc.camera_record(SURFACE_QUALCOMM_H264_CLSID));
        assert!(validate_need_input_stream(id, 1, 7, None).is_ok());
        assert!(validate_need_input_stream(id, 2, 7, None).is_err());
        assert!(validate_need_input_stream(id ^ 1, 1, 7, None).is_err());
        assert!(validate_need_input_stream(id, 1, 7, Some(8)).is_err());
    }

    const SURFACE_QCOM_H264: u128 = 0x7790_EE16_08E3_426D_AADA_F967_7430_8EA1;

    #[test]
    fn need_input_surface_qcom_uses_only_negotiated_input_when_id_is_missing() {
        for negotiated_id in [0, 17] {
            assert_eq!(
                validate_need_input_stream(SURFACE_QCOM_H264, 1, negotiated_id, None),
                Ok(())
            );
        }
    }

    #[test]
    fn need_input_missing_id_rejects_other_encoders_and_ambiguous_streams() {
        for (clsid, count) in [(0, 1), (SURFACE_QCOM_H264, 0), (SURFACE_QCOM_H264, 2)] {
            assert!(validate_need_input_stream(clsid, count, 0, None).is_err());
        }
    }

    #[test]
    fn need_input_present_id_must_match_even_for_surface_qcom() {
        assert!(validate_need_input_stream(SURFACE_QCOM_H264, 1, 17, Some(0)).is_err());
        assert_eq!(validate_need_input_stream(0, 1, 17, Some(17)), Ok(()));
    }

    #[test]
    fn encoder_shutdown_polls_initiated_until_completed() {
        use EncoderShutdownStatus::{Completed, Initiated};
        use std::{cell::Cell, time::Duration};

        let elapsed = Cell::new(Duration::ZERO);
        let mut states = [Initiated, Initiated, Completed].into_iter();
        let result = wait_for_encoder_shutdown(
            || Ok(states.next().expect("polled after COMPLETED")),
            || elapsed.get(),
            |pause| elapsed.set(elapsed.get() + pause),
        );
        assert_eq!(result, Ok(()));
        assert!(states.next().is_none());
        assert_eq!(elapsed.get(), Duration::from_millis(10));
    }

    #[test]
    fn encoder_shutdown_timeout_is_bounded_and_late_completion_is_unverified() {
        use EncoderShutdownStatus::{Completed, Initiated};
        use std::{cell::Cell, time::Duration};

        let elapsed = Cell::new(Duration::ZERO);
        for late_completion in [false, true] {
            elapsed.set(Duration::ZERO);
            let mut polls = 0;
            let result = wait_for_encoder_shutdown(
                || {
                    polls += 1;
                    assert!(polls <= 50, "polled after the shutdown deadline");
                    if late_completion {
                        elapsed.set(SHUTDOWN_BUDGET);
                        Ok(Completed)
                    } else {
                        Ok(Initiated)
                    }
                },
                || elapsed.get(),
                |pause| elapsed.set(elapsed.get() + pause),
            );
            assert_eq!(elapsed.get(), SHUTDOWN_BUDGET);
            assert_eq!(polls, if late_completion { 1 } else { 50 });
            assert!(result.unwrap_err().contains("deadline"));
        }
    }

    #[test]
    fn encoder_shutdown_rejects_unexpected_status_or_api_error_without_retry() {
        use EncoderShutdownStatus::Unexpected;
        use std::time::Duration;

        for (status, expected) in [
            (Ok(Unexpected(7)), "unexpected MFSHUTDOWN_STATUS(7)"),
            (
                Err("IMFShutdown.GetShutdownStatus: test HRESULT".into()),
                "test HRESULT",
            ),
        ] {
            let mut status = Some(status);
            let result = wait_for_encoder_shutdown(
                || status.take().expect("terminal failure must not be retried"),
                || Duration::ZERO,
                |_| panic!("terminal failure must not be polled"),
            );
            assert!(result.unwrap_err().contains(expected));
        }
    }

    #[test]
    fn direct_nv12_fills_exact_active_destination_and_rejects_wrong_extents() {
        // Nonuniform blocks, nonzero row padding, no last-row padding.
        let layout = BgraLayout::packed(4, 4).unwrap().with_pitch(20).unwrap();
        let mut pixels = [0x5a; 76];
        for (i, row) in pixels.chunks_mut(20).enumerate() {
            for (x, p) in row[..16].chunks_exact_mut(4).enumerate() {
                let bgra = match (i / 2, x / 2) {
                    (0, 0) => [0, 0, 255, 1],
                    (0, 1) => [0, 255, 0, 2],
                    (1, 0) => [255, 0, 0, 3],
                    _ => [255, 255, 255, 4],
                };
                p.copy_from_slice(&bgra);
            }
        }
        let rows = |i| pixels.get(layout.active_row(i)?);
        let mut out = [0u8; 26];
        convert_rows(layout, rows, &mut out[1..25], std::convert::identity).unwrap();
        assert_eq!(
            out,
            [
                0, 63, 63, 173, 173, 63, 63, 173, 173, 32, 32, 235, 235, 32, 32, 235, 235, 102,
                240, 42, 26, 240, 118, 128, 128, 0
            ]
        );
        let mut buffer = [std::mem::MaybeUninit::uninit(); 25];
        for n in [23, 25] {
            assert!(
                write_nv12(
                    layout,
                    |_| panic!("short or long allocation"),
                    &mut buffer[..n]
                )
                .is_err()
            );
        }
    }

    #[test]
    fn nv12_bt709_limited_primary_vectors_and_pitch() {
        for (bgra, expected) in [
            ([0, 0, 0, 255], [16, 128, 128]),
            ([255, 255, 255, 0], [235, 128, 128]),
            ([0, 0, 255, 0], [63, 102, 240]),
            ([0, 255, 0, 0], [173, 42, 26]),
            ([255, 0, 0, 0], [32, 240, 118]),
        ] {
            let mut rows = vec![231; 24];
            for row in [0, 12] {
                rows[row..row + 4].copy_from_slice(&bgra);
                rows[row + 4..row + 8].copy_from_slice(&bgra);
            }
            let nv12 = bgra_to_nv12(&rows, 2, 2, 12).unwrap();
            assert_eq!(
                nv12,
                [
                    expected[0],
                    expected[0],
                    expected[0],
                    expected[0],
                    expected[1],
                    expected[2]
                ]
            );
        }
    }

    #[test]
    fn nv12_needs_only_active_bytes_at_end_of_last_row() {
        let tight = [
            0, 0, 255, 255, 0, 255, 0, 255, 255, 0, 0, 255, 255, 255, 255, 255,
        ];
        let expected = bgra_to_nv12(&tight, 2, 2, 8).unwrap();
        for padding in [0x00, 0xff] {
            let mut rows = [padding; 20];
            rows[..8].copy_from_slice(&tight[..8]);
            rows[12..].copy_from_slice(&tight[8..]);
            assert_eq!(bgra_to_nv12(&rows, 2, 2, 12).unwrap(), expected);
            assert!(bgra_to_nv12(&rows[..19], 2, 2, 12).is_err());
        }
    }

    #[test]
    fn nv12_row_supplier_requires_exact_active_rows_and_checked_extent() {
        let packed = BgraLayout::packed(2, 2).unwrap();
        let pitched = packed.with_pitch(12).unwrap();
        assert_eq!(pitched.active_row(0), Some(0..8));
        assert_eq!(pitched.active_row(1), Some(12..20));
        assert_eq!(pitched.active_row(2), None);
        assert_eq!(pitched.active_row(usize::MAX), None);
        assert!(packed.with_pitch(7).is_err());
        assert!(packed.with_pitch(MAX_FRAME_BYTES / 2).is_ok());
        assert!(packed.with_pitch(MAX_FRAME_BYTES / 2 + 1).is_err());
        assert_eq!(
            packed.with_pitch(usize::MAX).err(),
            Some("mapped size overflow")
        );
        for invalid in [None, Some(&[0; 7][..]), Some(&[0; 12][..])] {
            assert!(
                bgra_rows_to_nv12(pitched, |index| match index {
                    0 => Some(&[0; 8]),
                    1 => invalid,
                    _ => panic!("out-of-bounds active row request"),
                })
                .is_err()
            );
        }
    }

    #[test]
    fn nv12_chroma_averages_a_full_two_by_two_block() {
        let pixels = [
            0, 0, 255, 255, 0, 255, 0, 255, 255, 0, 0, 255, 255, 255, 255, 255,
        ];
        let nv12 = bgra_to_nv12(&pixels, 2, 2, 8).unwrap();
        assert_eq!(&nv12[4..], &[128, 128]);
    }

    #[test]
    fn nv12_rejects_bad_dimensions_short_pitch_and_short_allocation() {
        for (w, h, pitch) in [
            (0, 2, 8),
            (3, 2, 12),
            (2, 3, 8),
            (2, 2, 7),
            (8194, 2, 32776),
            (2, 2, usize::MAX),
        ] {
            assert!(bgra_to_nv12(&[0; 16], w, h, pitch).is_err());
        }
        assert!(bgra_to_nv12(&[0; 15], 2, 2, 8).is_err());
    }

    #[test]
    fn annex_b_and_avcc_parse_without_guessing_length_prefixes() {
        let annex = [
            0, 0, 0, 1, 0x67, 66, 0, 30, 0, 0, 1, 0x68, 2, 0, 0, 1, 0x65, 3,
        ];
        let parsed = parse_h264(&annex, None).unwrap();
        assert_eq!(parsed.layout, "annex_b");
        assert_eq!(parsed.nal_types, [7, 8, 5]);
        let avcc = [0, 0, 0, 2, 0x65, 3];
        assert!(parse_h264(&avcc, None).is_err());
        assert_eq!(parse_h264(&avcc, Some(4)).unwrap().nal_types, [5]);
        assert!(parse_h264(&[0, 0, 0, 8, 0x65], Some(4)).is_err());
        assert!(parse_h264(&[0, 0, 1], None).is_err());
        assert!(parse_h264(&[0, 0, 1, 0xe5], None).is_err());
    }

    #[test]
    fn incomplete_parameter_sets_and_header_only_slices_are_rejected() {
        assert!(parse_h264(&[0, 0, 1, 0x67, 66], None).is_err());
        assert!(parse_h264(&[0, 0, 1, 0x68], None).is_err());
        assert!(parse_h264(&[0, 0, 1, 0x65], None).is_err());
    }

    // Parser-only framing fixtures, not decodable video or encoder evidence.
    fn framed_parameter_sets(length_size: Option<usize>, lengths: &[(u8, usize)]) -> Vec<u8> {
        let mut bytes = Vec::new();
        for &(kind, len) in lengths {
            if length_size.is_some() {
                bytes.extend_from_slice(&(len as u32).to_be_bytes());
            } else {
                bytes.extend_from_slice(&[0, 0, 0, 1]);
            }
            bytes.push(0x60 | kind);
            bytes.resize(bytes.len() + len - 1, 0x55);
        }
        bytes
    }

    #[test]
    fn inband_parameter_sets_enforce_exact_aggregate_cap_in_both_layouts() {
        for layout in [None, Some(4)] {
            let exact = framed_parameter_sets(layout, &[(7, 65_534), (8, 2), (5, 2)]);
            let parsed = parse_h264(&exact, layout).unwrap();
            assert_eq!(parsed.sps[0].len() + parsed.pps[0].len(), 65_536);
            let over = framed_parameter_sets(layout, &[(7, 65_535), (8, 2), (5, 2)]);
            assert!(parse_h264(&over, layout).is_err(), "layout {layout:?}");
        }
    }

    #[test]
    fn inband_parameter_sets_reject_many_small_sets_and_single_fragment_over_cap() {
        for layout in [None, Some(4)] {
            let mut many = vec![(7, 128); 511];
            many.push((8, 128));
            assert!(parse_h264(&framed_parameter_sets(layout, &many), layout).is_ok());
            many.push((8, 2));
            assert!(parse_h264(&framed_parameter_sets(layout, &many), layout).is_err());
            for kind in [7, 8] {
                let exact = framed_parameter_sets(layout, &[(kind, 65_536)]);
                assert!(parse_h264(&exact, layout).is_ok());
                let over = framed_parameter_sets(layout, &[(kind, 65_537)]);
                assert!(parse_h264(&over, layout).is_err());
            }
        }
    }

    #[test]
    fn inband_parameter_sets_reject_reviewer_annex_b_regression() {
        let mut bytes = framed_parameter_sets(None, &[(7, 65_537)]);
        bytes.extend_from_slice(&[0, 0, 1, 0x68, 0x55, 0, 0, 1, 0x65, 0x55]);
        assert_eq!(bytes.len(), 65_551);
        assert!(parse_h264(&bytes, None).is_err());
    }

    #[test]
    fn configuration_merge_checks_retained_group_and_is_atomic_on_failure() {
        for layout in [None, Some(4)] {
            for replace_sps in [false, true] {
                let mut config = CodecConfig {
                    length_size: layout,
                    sps: vec![vec![0x67; 32_768]],
                    pps: vec![vec![0x68; 32_768]],
                };
                for (length, succeeds) in [(32_768, true), (32_769, false)] {
                    let kind = if replace_sps { 7 } else { 8 };
                    let framed = framed_parameter_sets(layout, &[(kind, length)]);
                    let parsed = parse_h264(&framed, layout).unwrap();
                    let before = (config.sps.clone(), config.pps.clone());
                    assert_eq!(
                        config.update_parameter_sets(parsed.sps, parsed.pps).is_ok(),
                        succeeds
                    );
                    if !succeeds {
                        assert_eq!((&config.sps, &config.pps), (&before.0, &before.1));
                    }
                }
                assert_eq!(config.length_size, layout);
                // Replacing both groups must count the replacement, not the old groups too.
                config
                    .update_parameter_sets(vec![vec![0x67; 4]], vec![vec![0x68; 2]])
                    .unwrap();
                assert_eq!((config.sps[0].len(), config.pps[0].len()), (4, 2));
            }
        }
    }

    #[test]
    fn configuration_merge_checks_many_new_sets_with_retained_configuration() {
        assert_eq!(
            checked_config_bytes(MAX_CONFIG_BYTES, 0),
            Ok(MAX_CONFIG_BYTES)
        );
        assert!(checked_config_bytes(MAX_CONFIG_BYTES, 1).is_err());
        assert!(checked_config_bytes(usize::MAX, 1).is_err());
        let mut config = CodecConfig {
            sps: vec![vec![0x67; 32_768]],
            pps: vec![vec![0x68; 2]],
            ..Default::default()
        };
        config
            .update_parameter_sets(Vec::new(), vec![vec![0x68; 128]; 256])
            .unwrap();
        let before = config.pps.clone();
        let mut too_many_bytes = before.clone();
        too_many_bytes.push(vec![0x68; 2]);
        assert!(
            config
                .update_parameter_sets(Vec::new(), too_many_bytes)
                .is_err()
        );
        assert_eq!(config.pps, before);
        assert!(config.update_parameter_sets(Vec::new(), Vec::new()).is_ok());
    }

    fn preflight_lengths(
        total: usize,
        count: usize,
        lengths: &[usize],
    ) -> Result<usize, &'static str> {
        let mut preflight = EncodedSamplePreflight::new(total, count)?;
        for &length in lengths {
            preflight.add_buffer(length)?;
        }
        preflight.finish()
    }

    #[test]
    fn output_preflight_accepts_exact_byte_and_count_boundaries() {
        assert_eq!(preflight_lengths(3, 2, &[1, 2]), Ok(3));
        assert_eq!(
            preflight_lengths(MAX_ENCODED_BYTES, 2, &[MAX_ENCODED_BYTES / 2; 2]),
            Ok(MAX_ENCODED_BYTES)
        );
        assert_eq!(preflight_lengths(1024, 1024, &[1; 1024]), Ok(1024));
    }

    #[test]
    fn output_preflight_rejects_bad_advertised_total_and_overflow_sized_counts() {
        for total in [0, MAX_ENCODED_BYTES + 1, usize::MAX] {
            assert!(EncodedSamplePreflight::new(total, 1).is_err());
        }
        for count in [0, 1025, u32::MAX as usize, usize::MAX] {
            assert!(EncodedSamplePreflight::validate_buffer_count(count).is_err());
            assert!(EncodedSamplePreflight::new(1, count).is_err());
        }
    }

    #[test]
    fn output_preflight_rejects_oversized_buffer_and_checked_aggregate() {
        for length in [MAX_ENCODED_BYTES + 1, usize::MAX] {
            assert!(preflight_lengths(1, 1, &[length]).is_err());
        }
        assert!(
            preflight_lengths(
                MAX_ENCODED_BYTES,
                2,
                &[MAX_ENCODED_BYTES / 2, MAX_ENCODED_BYTES / 2 + 1]
            )
            .is_err()
        );
        assert!(preflight_lengths(MAX_ENCODED_BYTES, 1024, &[32_769; 1024]).is_err());
    }

    #[test]
    fn output_preflight_requires_actual_sum_and_buffer_count_to_match() {
        for total in [2, 4] {
            assert!(preflight_lengths(total, 2, &[1, 2]).is_err());
        }
        assert!(preflight_lengths(3, 2, &[3]).is_err());
        assert!(preflight_lengths(3, 1, &[3, 0]).is_err());
    }

    #[test]
    fn output_preflight_allows_empty_components_but_never_empty_payload() {
        assert_eq!(preflight_lengths(2, 3, &[0, 2, 0]), Ok(2));
        assert!(preflight_lengths(1, 2, &[0, 0]).is_err());
        assert!(preflight_lengths(0, 1, &[0]).is_err());
    }

    #[test]
    fn configuration_extracts_sps_pps_and_avcc_length_size() {
        let annex = [0, 0, 1, 0x67, 66, 0, 30, 0, 0, 1, 0x68, 1];
        let config = parse_config(&annex).unwrap();
        assert_eq!(config.sps, [vec![0x67, 66, 0, 30]]);
        assert_eq!(config.pps, [vec![0x68, 1]]);
        assert_eq!(config.length_size, None);
        let avcc = [
            1, 66, 0, 30, 255, 225, 0, 4, 0x67, 66, 0, 30, 1, 0, 2, 0x68, 1,
        ];
        assert_eq!(parse_config(&avcc).unwrap().length_size, Some(4));
        for end in 0..avcc.len() {
            assert!(parse_config(&avcc[..end]).is_err());
        }
    }

    #[test]
    fn one_frame_async_state_requires_events_input_and_complete_drain() {
        let mut state = EncodeState::default();
        assert!(state.accept_input().is_err());
        assert!(state.have_output().is_err());
        assert!(state.drain_complete().is_err());
        state.need_input().unwrap();
        state.accept_input().unwrap();
        assert!(state.accept_input().is_err());
        state.begin_drain().unwrap();
        state.have_output().unwrap();
        state.drain_complete().unwrap();
        assert!(state.complete());
        assert!(state.have_output().is_err());
    }

    #[test]
    fn empty_drain_does_not_prove_encode() {
        let mut state = EncodeState::default();
        state.need_input().unwrap();
        state.accept_input().unwrap();
        state.begin_drain().unwrap();
        state.drain_complete().unwrap();
        assert!(!state.complete());
    }
}

//! H.264 / HEVC en Annex B (lo que entrega Media Foundation) → lo que espera
//! FLV: NAL units con prefijo de longitud y el registro de configuración del
//! decodificador (`avcC` o `hvcC`, ISO 14496-15).

/// Tipos de NAL que el registro de configuración lleva aparte o que FLV no necesita.
struct NalTypes {
    vps: Option<u8>,
    sps: u8,
    pps: u8,
    /// Delimitador de unidad de acceso.
    aud: u8,
}

const H264: NalTypes = NalTypes { vps: None, sps: 7, pps: 8, aud: 9 };
const HEVC: NalTypes = NalTypes { vps: Some(32), sps: 33, pps: 34, aud: 35 };

fn nal_type(nalu: &[u8], hevc: bool) -> u8 {
    if hevc { (nalu[0] >> 1) & 0x3F } else { nalu[0] & 0x1F }
}

/// Un frame separado en sus partes.
#[derive(Debug, Default, PartialEq)]
pub(super) struct AccessUnit<'a> {
    pub vps: Option<&'a [u8]>,
    pub sps: Option<&'a [u8]>,
    pub pps: Option<&'a [u8]>,
    /// NAL units del frame (sin conjuntos de parámetros ni AUD).
    pub nalus: Vec<&'a [u8]>,
}

impl<'a> AccessUnit<'a> {
    pub fn parse(stream: &'a [u8], hevc: bool) -> Self {
        let types = if hevc { &HEVC } else { &H264 };
        let mut unit = Self::default();
        for nalu in nal_units(stream) {
            let kind = nal_type(nalu, hevc);
            if Some(kind) == types.vps {
                unit.vps = unit.vps.or(Some(nalu));
            } else if kind == types.sps {
                unit.sps = unit.sps.or(Some(nalu));
            } else if kind == types.pps {
                unit.pps = unit.pps.or(Some(nalu));
            } else if kind != types.aud {
                unit.nalus.push(nalu);
            }
        }
        unit
    }

    /// Bytes del frame con prefijos de longitud.
    pub fn len_prefixed(&self) -> usize {
        self.nalus.iter().map(|n| 4 + n.len()).sum()
    }

    pub fn write_len_prefixed(&self, out: &mut Vec<u8>) {
        for nalu in &self.nalus {
            out.extend_from_slice(&(nalu.len() as u32).to_be_bytes());
            out.extend_from_slice(nalu);
        }
    }

    /// Registro de configuración (`hvcC` o `avcC`) con los conjuntos de
    /// parámetros de este frame o, si faltan, los de `fallback`.
    pub fn decoder_config(&self, fallback: &AccessUnit<'_>, hevc: bool) -> Option<Vec<u8>> {
        let sps = self.sps.or(fallback.sps)?;
        let pps = self.pps.or(fallback.pps)?;
        if hevc { hevc_config(self.vps.or(fallback.vps)?, sps, pps) } else { avc_config(sps, pps) }
    }
}

/// NAL units de un flujo Annex B, sin códigos de inicio. Una NAL nunca termina
/// en cero, así que los ceros antes del siguiente código de inicio no son suyos.
fn nal_units(stream: &[u8]) -> Vec<&[u8]> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= stream.len() {
        if stream[i..i + 3] == [0, 0, 1] {
            starts.push(i + 3);
            i += 3;
        } else {
            i += 1;
        }
    }
    let mut units = Vec::with_capacity(starts.len());
    for (k, &start) in starts.iter().enumerate() {
        let end = starts.get(k + 1).map_or(stream.len(), |&next| next - 3);
        let mut nalu = &stream[start..end.max(start)];
        while let [rest @ .., 0] = nalu {
            nalu = rest;
        }
        if !nalu.is_empty() {
            units.push(nalu);
        }
    }
    units
}

/// Perfiles H.264 con los cuatro bytes extra de formato de croma en el `avcC`.
const AVC_HIGH_PROFILES: [u8; 4] = [100, 110, 122, 144];

/// AVCDecoderConfigurationRecord. `None` si el SPS es corto.
fn avc_config(sps: &[u8], pps: &[u8]) -> Option<Vec<u8>> {
    let (profile, compatibility, level) = (*sps.get(1)?, *sps.get(2)?, *sps.get(3)?);
    let mut config = Vec::with_capacity(16 + sps.len() + pps.len());
    // Versión, perfil, compatibilidad, nivel; longitudes de 4 bytes; un SPS.
    config.extend_from_slice(&[1, profile, compatibility, level, 0xFF, 0xE1]);
    push_sized(&mut config, sps)?;
    config.push(1);
    push_sized(&mut config, pps)?;
    if AVC_HIGH_PROFILES.contains(&profile) {
        // 4:2:0, 8 bits de luma y croma, sin extensiones de SPS: lo que produce el compositor.
        config.extend_from_slice(&[0xFC | 1, 0xF8, 0xF8, 0]);
    }
    Some(config)
}

/// Bytes del SPS de HEVC tras su cabecera hasta el `general_level_idc`: el
/// byte de capas temporales y los 12 del perfil general.
const HEVC_SPS_PREFIX: usize = 13;

/// HEVCDecoderConfigurationRecord. `None` si el SPS es corto.
fn hevc_config(vps: &[u8], sps: &[u8], pps: &[u8]) -> Option<Vec<u8>> {
    // Tras los 2 bytes de cabecera NAL: id del VPS (4 bits), capas temporales
    // menos 1 (3), anidamiento (1); y el profile_tier_level general.
    let rbsp = unescape(sps.get(2..)?, HEVC_SPS_PREFIX);
    let [layers, ptl @ ..] = rbsp.get(..HEVC_SPS_PREFIX)? else { return None };
    let sub_layers = ((layers >> 1) & 0x07) + 1;
    let nested = layers & 1;
    let mut config = Vec::with_capacity(64 + vps.len() + sps.len() + pps.len());
    config.push(1);
    // Espacio, nivel y perfil; compatibilidad (4); restricciones (6); nivel.
    config.extend_from_slice(ptl);
    config.extend_from_slice(&[
        0xF0, 0x00, // min_spatial_segmentation_idc
        0xFC,       // parallelismType
        0xFC | 1,   // chroma_format_idc: 4:2:0 (lo que produce el compositor)
        0xF8,       // bit_depth_luma_minus8
        0xF8,       // bit_depth_chroma_minus8
        0x00, 0x00, // avgFrameRate
        (sub_layers << 3) | (nested << 2) | 3, // longitudes de 4 bytes
        3,          // numOfArrays
    ]);
    for (kind, nalu) in [(HEVC.vps?, vps), (HEVC.sps, sps), (HEVC.pps, pps)] {
        // array_completeness = 1: el flujo no trae otros conjuntos de este tipo.
        config.push(0x80 | kind);
        config.extend_from_slice(&1u16.to_be_bytes());
        push_sized(&mut config, nalu)?;
    }
    Some(config)
}

/// Longitud de 16 bits y el contenido. `None` si no cabe.
fn push_sized(out: &mut Vec<u8>, data: &[u8]) -> Option<()> {
    out.extend_from_slice(&u16::try_from(data.len()).ok()?.to_be_bytes());
    out.extend_from_slice(data);
    Some(())
}

/// Los primeros `limit` bytes del RBSP: sin los bytes de prevención de
/// emulación (`00 00 03` → `00 00`).
fn unescape(payload: &[u8], limit: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(limit);
    let mut zeros = 0;
    for &byte in payload {
        if out.len() == limit {
            break;
        }
        if zeros >= 2 && byte == 3 {
            zeros = 0;
            continue;
        }
        zeros = if byte == 0 { zeros + 1 } else { 0 };
        out.push(byte);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const SPS: [u8; 5] = [0x67, 100, 0, 31, 0xAC];
    const PPS: [u8; 3] = [0x68, 0xEE, 0x3C];

    fn annex_b(nalus: &[&[u8]]) -> Vec<u8> {
        nalus.iter().flat_map(|n| [0, 0, 0, 1].iter().chain(n.iter()).copied()).collect()
    }

    #[test]
    fn splits_parameter_sets_and_prefixes_lengths() {
        let mut stream = annex_b(&[&[0x09, 0xF0], &SPS]);
        stream.extend([0, 0, 1]);
        stream.extend(PPS);
        stream.extend([0, 0, 0, 1, 0x65, 0x88, 0x00, 0x01, 0x00, 0x00]);
        stream.extend([0, 0, 1, 0x06, 0x05]);
        let unit = AccessUnit::parse(&stream, false);
        assert_eq!((unit.sps, unit.pps, unit.vps), (Some(&SPS[..]), Some(&PPS[..]), None));
        // Los ceros finales del IDR son del siguiente código de inicio.
        assert_eq!(unit.nalus, [&[0x65, 0x88, 0x00, 0x01][..], &[0x06, 0x05][..]]);
        let mut out = Vec::new();
        unit.write_len_prefixed(&mut out);
        assert_eq!(out, [0, 0, 0, 4, 0x65, 0x88, 0x00, 0x01, 0, 0, 0, 2, 0x06, 0x05]);
        assert_eq!(unit.len_prefixed(), out.len());
    }

    #[test]
    fn garbage_without_start_codes_has_no_units() {
        assert_eq!(AccessUnit::parse(&[1, 2, 3, 4], false), AccessUnit::default());
        assert_eq!(AccessUnit::parse(&[], true), AccessUnit::default());
    }

    #[test]
    fn avc_config_follows_iso_14496_15() {
        let stream = annex_b(&[&SPS, &PPS]);
        let unit = AccessUnit::parse(&stream, false);
        let config = unit.decoder_config(&AccessUnit::default(), false).unwrap();
        let mut expected = vec![1, 100, 0, 31, 0xFF, 0xE1, 0, 5];
        expected.extend(SPS);
        expected.extend([1, 0, 3]);
        expected.extend(PPS);
        expected.extend([0xFD, 0xF8, 0xF8, 0]);
        assert_eq!(config, expected);
        assert_eq!(avc_config(&[0x67, 66], &PPS), None);
    }

    /// SPS de HEVC Main nivel 4.1 (tal como lo emite un codificador): una
    /// capa temporal, anidamiento, y un `00 00 03` en las restricciones.
    const HEVC_VPS: [u8; 4] = [0x40, 0x01, 0x0C, 0x01];
    const HEVC_SPS: [u8; 18] =
        [0x42, 0x01, 0x01, 0x01, 0x60, 0x00, 0x00, 0x00, 0x90, 0x00, 0x00, 0x03, 0x00, 0x00, 0x03, 0x00, 0x7B, 0xA0];
    const HEVC_PPS: [u8; 4] = [0x44, 0x01, 0xC1, 0x72];

    #[test]
    fn hevc_frames_take_parameter_sets_from_the_header_when_missing() {
        let header = annex_b(&[&HEVC_VPS, &HEVC_SPS, &HEVC_PPS]);
        let frame = annex_b(&[&[0x46, 0x01, 0x50], &[0x26, 0x01, 0xAF, 0x09]]);
        let (header, unit) = (AccessUnit::parse(&header, true), AccessUnit::parse(&frame, true));
        // El AUD (tipo 35) se descarta; el IDR (tipo 19) se queda.
        assert_eq!(unit.nalus, [&[0x26, 0x01, 0xAF, 0x09][..]]);
        let config = unit.decoder_config(&header, true).unwrap();
        assert_eq!(config[0], 1);
        // Perfil Main (1), compatibilidad 0x60000000, restricciones 0x90…, nivel 123 (4.1).
        assert_eq!(&config[1..13], &[0x01, 0x60, 0x00, 0x00, 0x00, 0x90, 0x00, 0x00, 0x00, 0x00, 0x00, 0x7B]);
        assert_eq!(&config[13..22], &[0xF0, 0x00, 0xFC, 0xFD, 0xF8, 0xF8, 0x00, 0x00, 0x0F]);
        assert_eq!(config[22], 3);
        let arrays = &config[23..];
        assert_eq!(&arrays[..5], &[0x80 | 32, 0, 1, 0, 4]);
        assert_eq!(&arrays[5..9], &HEVC_VPS);
        assert_eq!(&arrays[9..14], &[0x80 | 33, 0, 1, 0, 18]);
        assert_eq!(arrays.len(), 5 + 4 + 5 + 18 + 5 + 4);
        assert_eq!(AccessUnit::default().decoder_config(&AccessUnit::default(), true), None);
    }
}

use super::*;
use flate2::{Compression, write::ZlibEncoder};
use std::io::Write;

fn chunk(kind: &[u8; 4], data: &[u8]) -> Vec<u8> {
    let mut out = (data.len() as u32).to_be_bytes().to_vec();
    out.extend(kind);
    out.extend(data);
    out.extend(crc32fast::hash(&out[4..]).to_be_bytes());
    out
}

fn png(parts: &[Vec<u8>]) -> Vec<String> {
    let mut f = tempfile::NamedTempFile::new().unwrap();
    f.write_all(b"\x89PNG\r\n\x1a\n").unwrap();
    for c in parts {
        f.write_all(c).unwrap();
    }
    f.write_all(&chunk(b"IEND", &[])).unwrap();
    extract(f.path()).unwrap()
}

fn compressed(text: &[u8]) -> Vec<u8> {
    let mut enc = ZlibEncoder::new(Vec::new(), Compression::fast());
    enc.write_all(text).unwrap();
    enc.finish().unwrap()
}

#[test]
fn raw_json_and_negative_or_unreferenced_nodes_never_become_tags() {
    let graph = serde_json::json!({
        "1":{"inputs":{"weight_dtype":"fp8_e4m3fn", "unet_name": "model.safetensors", "extra":"x".repeat(80_000)},"class_type":"UNETLoader"},
        "2":{"inputs":{"text":"city_lights, (night:1.2), <lora:noise:0.5>, city lights"},"class_type":"CLIPTextEncode"},
        "3":{"inputs":{"text":"watermark, blur"},"class_type":"CLIPTextEncode"},
        "4":{"inputs":{"text":"not connected"},"class_type":"CLIPTextEncode"},
        "5":{"inputs":{"positive":["6",0], "negative":["3",0]},"class_type":"KSampler"},
        "6":{"inputs":{"positive":["7",0],"negative":["3",0]},"class_type":"ControlNetApplyAdvanced"},
        "7":{"inputs":{"conditioning_1":["2",0],"conditioning_2":["7",0]},"class_type":"ConditioningCombine"}
    }).to_string();
    let tags = png(&[
        chunk(b"tEXt", format!("workflow\0{graph}").as_bytes()),
        chunk(b"IDAT", &vec![0; 80_000]),
        chunk(b"tEXt", format!("prompt\0{graph}").as_bytes()),
    ]);
    assert_eq!(tags, ["city lights", "night"]);
    for broken in [
        r#"{"1": {"inputs": {"weight_dtype": "fp8", "2": "#,
        r#"{"1": {"inputs": {"weight_dtype": "auto"}}, "2": {}}"#,
        r#"["1", "inputs", "weight_dtype", "2"]"#,
        "not even JSON, cake, 42",
    ] {
        assert!(png(&[chunk(b"tEXt", format!("prompt\0{broken}").as_bytes())]).is_empty());
    }
    assert!(png(&[chunk(b"tEXt", format!("parameters\0{graph}").as_bytes())]).is_empty());
}

#[test]
fn handles_text_variants_weights_and_only_positive_parameters() {
    let p = "cat, (soft light:1.25), <lora:animal:0.6>, [銀色], cat, 132, seed:42\nblue_eyes\nNegative prompt: blurry, noise\nSteps: 24, Model: hi";
    let z = compressed(p.as_bytes());
    for c in [
        chunk(b"tEXt", format!("parameters\0{p}").as_bytes()),
        chunk(b"zTXt", &[b"parameters\0\0".as_slice(), &z].concat()),
        chunk(
            b"iTXt",
            format!("parameters\0\0\0en\0translated\0{p}").as_bytes(),
        ),
        chunk(
            b"iTXt",
            &[b"parameters\0\x01\0\0\0".as_slice(), &z].concat(),
        ),
    ] {
        assert_eq!(png(&[c]), ["cat", "soft light", "銀色", "blue eyes"]);
    }
}

#[test]
fn skips_bad_crc_oversize_and_unsupported_graphs() {
    let mut bad = chunk(b"tEXt", b"parameters\0hi");
    *bad.last_mut().unwrap() ^= 1;
    assert!(png(&[bad]).is_empty());
    let oversized = compressed(&vec![b'x'; 2 * 1024 * 1024 + 1]);
    assert!(
        png(&[chunk(
            b"zTXt",
            &[b"parameters\0\0".as_slice(), &oversized].concat()
        )])
        .is_empty()
    );
    let graph = r#"{"1":{"class_type":"CLIPTextEncode","inputs":{"text":"unwanted"}},"2":{"class_type":"RandomNode","inputs":{"positive":["1",0]}}}"#;
    assert!(png(&[chunk(b"tEXt", format!("prompt\0{graph}").as_bytes())]).is_empty());
}

#[test]
fn exif_only_accepts_explicit_generation_metadata() {
    let mut tags = Tags::default();
    tags.exif_text("Family picnic, park, September", true);
    tags.exif_text("CameraMake", false);
    tags.exif_text("workflow: {\"nodes\": [1,2,3]}", true);
    assert!(tags.items.is_empty());
    tags.exif_text(
        "Moon, stars\nNegative prompt: daylight\nSteps: 20, CFG scale: 5",
        true,
    );
    assert_eq!(tags.items, ["moon", "stars"]);
    let graph = r#"{"1":{"class_type":"CLIPTextEncodeSDXL","inputs":{"text_g":"forest","text_l":"forest, leaves"}},"2":{"class_type":"KSamplerAdvanced","inputs":{"positive":["1",0]}}}"#;
    tags.exif_text(&format!("prompt:{graph}"), false);
    assert_eq!(tags.items, ["moon", "stars", "forest", "leaves"]);
}

#[test]
fn settings_are_discarded_before_filtering_json_and_quoted_values() {
    let prompt = "sunset, crisp_edges, river\nnEgAtIvE pRoMpT: watermark, shadow\nSteps: 50, Model: \"abc\", Extra: {\"123\":true}";
    assert_eq!(
        png(&[chunk(b"tEXt", format!("parameters\0{prompt}").as_bytes())]),
        ["sunset", "crisp edges", "river"]
    );
    assert_eq!(
        png(&[chunk(
            b"tEXt",
            b"parameters\0garden, (grass:1.3)\n  SEED: 19, noisy"
        )]),
        ["garden", "grass"]
    );
}

// A real little-endian TIFF payload. IFD0 points to a nested Exif IFD,
// whose UserComment sits immediately past its entry and the next-IFD offset.
fn exif_comment(payload: &[u8]) -> Vec<u8> {
    let mut tiff =
        b"II*\0\x08\0\0\0\x01\0\x69\x87\x04\0\x01\0\0\0\x1a\0\0\0\0\0\0\0\x01\0\x86\x92\x07\0"
            .to_vec();
    tiff.extend((payload.len() as u32).to_le_bytes());
    tiff.extend(44u32.to_le_bytes());
    tiff.extend(0u32.to_le_bytes());
    assert_eq!(tiff.len(), 44);
    tiff.extend(payload);
    tiff
}

#[test]
fn reads_utf16_and_ascii_comments_from_jpeg_and_webp_but_not_camera_notes() {
    let extract_bytes = |bytes: &[u8]| {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(bytes).unwrap();
        extract(file.path()).unwrap()
    };
    for (note, expected) in [
        ("camera test, orange, day", vec![]),
        (
            "Blue_bells, 海岸\nNegative prompt: pink, day\nSteps: 20",
            vec!["blue bells", "海岸"],
        ),
    ] {
        let mut be = b"UNICODE\0".to_vec();
        be.extend(note.encode_utf16().flat_map(u16::to_be_bytes));
        let mut le = b"UNICODE\0\xff\xfe".to_vec();
        le.extend(note.encode_utf16().flat_map(u16::to_le_bytes));
        for value in [
            be,
            le,
            [b"ASCII\0\0\0".as_slice(), note.as_bytes()].concat(),
        ] {
            let tiff = exif_comment(&value);
            let exif = [b"Exif\0\0".as_slice(), &tiff].concat();
            let mut jpeg = vec![0xff, 0xd8, 0xff, 0xe1];
            jpeg.extend(((exif.len() + 2) as u16).to_be_bytes());
            jpeg.extend(&exif);
            jpeg.extend([0xff, 0xd9]);
            assert_eq!(extract_bytes(&jpeg), expected);
            for payload in [&exif, &tiff] {
                let mut webp = b"RIFF".to_vec();
                webp.extend((payload.len() as u32 + 12 + (payload.len() % 2) as u32).to_le_bytes());
                webp.extend(b"WEBPEXIF");
                webp.extend((payload.len() as u32).to_le_bytes());
                webp.extend(payload);
                if payload.len() % 2 == 1 {
                    webp.push(0);
                }
                assert_eq!(extract_bytes(&webp), expected);
            }
        }
    }
}

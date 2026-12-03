//! End-to-end functional test of the C FFI layer, exercised directly (no cgo/Go).
//! Proves the `extern "C"` API in `src/ffi.rs` drives the muxer to a valid MP4.

use muxide::ffi;

fn concat(parts: &[&[u8]]) -> Vec<u8> {
    let mut v = Vec::new();
    for p in parts {
        v.extend_from_slice(p);
    }
    v
}

fn read_last_error() -> String {
    let mut buf = [0u8; 1024];
    let n = ffi::muxide_last_error(buf.as_mut_ptr() as *mut _, buf.len());
    if n == 0 {
        return "(no error message)".to_string();
    }
    String::from_utf8_lossy(&buf[..n]).into_owned()
}

#[test]
fn ffi_muxes_valid_mp4() {
    let sps = [0x00, 0x00, 0x00, 0x01, 0x67, 0x64, 0x00, 0x1f];
    let pps = [0x00, 0x00, 0x00, 0x01, 0x68, 0xce, 0x3c, 0x80];
    let idr = [0x00, 0x00, 0x00, 0x01, 0x65, 0x88, 0x84, 0x00];
    let slice = [0x00, 0x00, 0x00, 0x01, 0x61, 0x88, 0x84, 0x00];
    let keyframe = concat(&[&sps, &pps, &idr]);
    let pframe = concat(&[&slice]);

    let h = ffi::muxide_new(0, 1280, 720, 30.0);
    assert!(
        !h.is_null(),
        "muxide_new returned null: {}",
        read_last_error()
    );
    assert_eq!(
        ffi::muxide_write_video(h, 0.0, keyframe.as_ptr(), keyframe.len(), 1),
        0,
        "write keyframe: {}",
        read_last_error()
    );
    assert_eq!(
        ffi::muxide_write_video(h, 1.0 / 30.0, pframe.as_ptr(), pframe.len(), 0),
        0,
        "write pframe: {}",
        read_last_error()
    );
    assert_eq!(ffi::muxide_finish(h), 0, "finish: {}", read_last_error());

    let len = ffi::muxide_output_length(h);
    assert!(len > 0, "empty output");
    let mut out = vec![0u8; len];
    let copied = ffi::muxide_output_copy(h, out.as_mut_ptr(), len);
    assert_eq!(copied, len, "output_copy length mismatch");
    ffi::muxide_free(h);

    assert_eq!(
        &out[4..8],
        b"ftyp",
        "output is not an MP4 (missing ftyp box)"
    );
    let s = String::from_utf8_lossy(&out);
    assert!(s.contains("moov"), "MP4 missing moov box");
    assert!(s.contains("mdat"), "MP4 missing mdat box");
}

fn read_hex_fixture(dir: &str, name: &str) -> Vec<u8> {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures")
        .join(dir)
        .join(name);
    let contents = std::fs::read_to_string(&path).expect("fixture must be readable");
    let hex: String = contents.chars().filter(|c| !c.is_whitespace()).collect();
    let mut out = Vec::with_capacity(hex.len() / 2);
    for i in (0..hex.len()).step_by(2) {
        out.push(u8::from_str_radix(&hex[i..i + 2], 16).expect("valid hex"));
    }
    out
}

fn unique_temp_path(tag: &str) -> std::path::PathBuf {
    std::env::temp_dir().join(format!(
        "muxide-ffi-{}-{}-{}.mp4",
        tag,
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ))
}

/// Top-level box walk that understands the 16-byte largesize header.
fn top_boxes(data: &[u8]) -> Vec<(u32, [u8; 4], usize, usize)> {
    let mut out = Vec::new();
    let mut cursor = 0;
    while cursor + 8 <= data.len() {
        let size32 = u32::from_be_bytes(data[cursor..cursor + 4].try_into().unwrap());
        let typ: [u8; 4] = data[cursor + 4..cursor + 8].try_into().unwrap();
        let size = if size32 == 1 {
            if cursor + 16 > data.len() {
                break;
            }
            u64::from_be_bytes(data[cursor + 8..cursor + 16].try_into().unwrap()) as usize
        } else {
            size32 as usize
        };
        if size < 8 || cursor + size > data.len() {
            break;
        }
        out.push((size32, typ, cursor, size));
        cursor += size;
    }
    out
}

/// Walk moov -> trak -> mdia -> minf -> stbl and return the stsz sample count.
fn stsz_sample_count(data: &[u8]) -> usize {
    fn find(haystack: &[u8], typ: [u8; 4]) -> &[u8] {
        let mut cursor = 0;
        while cursor + 8 <= haystack.len() {
            let size =
                u32::from_be_bytes(haystack[cursor..cursor + 4].try_into().unwrap()) as usize;
            if size < 8 || cursor + size > haystack.len() {
                break;
            }
            if haystack[cursor + 4..cursor + 8] == typ {
                return &haystack[cursor..cursor + size];
            }
            cursor += size;
        }
        panic!("missing box {:?}", std::str::from_utf8(&typ).unwrap());
    }
    let top = top_boxes(data);
    let moov = top.iter().find(|b| b.1 == *b"moov").expect("missing moov");
    let moov_payload = &data[moov.2 + 8..moov.2 + moov.3];
    let trak = find(moov_payload, *b"trak");
    let mdia = find(&trak[8..], *b"mdia");
    let minf = find(&mdia[8..], *b"minf");
    let stbl = find(&minf[8..], *b"stbl");
    let stsz = find(&stbl[8..], *b"stsz");
    u32::from_be_bytes(stsz[16..20].try_into().unwrap()) as usize
}

#[test]
fn ffi_file_muxer_writes_streaming_layout() {
    let frame0 = read_hex_fixture("video_samples", "frame0_key.264");
    let frame1 = read_hex_fixture("video_samples", "frame1_p.264");
    let path = unique_temp_path("video");
    let cpath = std::ffi::CString::new(path.to_str().unwrap()).unwrap();

    let h = ffi::muxide_new_file(cpath.as_ptr(), 0, 1280, 720, 30.0);
    assert!(
        !h.is_null(),
        "muxide_new_file returned null: {}",
        read_last_error()
    );
    assert_eq!(
        ffi::muxide_write_video(h, 0.0, frame0.as_ptr(), frame0.len(), 1),
        0,
        "write keyframe: {}",
        read_last_error()
    );
    assert_eq!(
        ffi::muxide_write_video(h, 1.0 / 30.0, frame1.as_ptr(), frame1.len(), 0),
        0,
        "write pframe: {}",
        read_last_error()
    );
    assert_eq!(ffi::muxide_finish(h), 0, "finish: {}", read_last_error());
    // File-backed handles expose no in-memory output.
    assert_eq!(ffi::muxide_output_length(h), 0);
    let mut probe = [0u8; 8];
    assert_eq!(
        ffi::muxide_output_copy(h, probe.as_mut_ptr(), probe.len()),
        0
    );
    assert!(
        read_last_error().contains("no in-memory output"),
        "expected file-backed output error"
    );
    ffi::muxide_free(h);

    let bytes = std::fs::read(&path).expect("output file must exist");
    let top = top_boxes(&bytes);
    assert_eq!(top.len(), 3, "expected ftyp, mdat, moov in order");
    assert_eq!(top[0].1, *b"ftyp");
    assert_eq!(top[1].1, *b"mdat");
    assert_eq!(top[1].0, 1, "streaming mdat must use largesize");
    assert_eq!(top[2].1, *b"moov");
    assert_eq!(stsz_sample_count(&bytes), 2);
    std::fs::remove_file(&path).ok();
}

#[test]
fn ffi_file_muxer_audio_only_layout() {
    let a0 = read_hex_fixture("audio_samples", "frame0.aac.adts");
    let path = unique_temp_path("audio");
    let cpath = std::ffi::CString::new(path.to_str().unwrap()).unwrap();

    let h = ffi::muxide_new_file_audio_only(cpath.as_ptr(), 0, 48_000, 2);
    assert!(
        !h.is_null(),
        "muxide_new_file_audio_only returned null: {}",
        read_last_error()
    );
    assert_eq!(
        ffi::muxide_write_audio(h, 0.0, a0.as_ptr(), a0.len()),
        0,
        "write audio: {}",
        read_last_error()
    );
    assert_eq!(ffi::muxide_finish(h), 0, "finish: {}", read_last_error());
    ffi::muxide_free(h);

    let bytes = std::fs::read(&path).expect("output file must exist");
    let top = top_boxes(&bytes);
    assert_eq!(top.len(), 3, "expected ftyp, mdat, moov in order");
    assert_eq!(top[0].1, *b"ftyp");
    assert_eq!(top[1].1, *b"mdat");
    assert_eq!(top[2].1, *b"moov");
    assert_eq!(stsz_sample_count(&bytes), 1);
    std::fs::remove_file(&path).ok();
}

#[test]
fn ffi_new_file_rejects_bad_paths() {
    // Null path.
    let h = ffi::muxide_new_file(std::ptr::null(), 0, 640, 480, 30.0);
    assert!(h.is_null(), "null path must return NULL");
    assert!(
        !read_last_error().is_empty() && read_last_error() != "(no error message)",
        "null path must set an error"
    );
    // Non-UTF-8 path.
    let bad = [0xFFu8, 0x00];
    let h = ffi::muxide_new_file(bad.as_ptr() as *const _, 0, 640, 480, 30.0);
    assert!(h.is_null(), "non-UTF-8 path must return NULL");
    assert!(
        read_last_error().contains("UTF-8"),
        "non-UTF-8 path must set an error"
    );
}

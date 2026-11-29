// SPDX-License-Identifier: GPL-3.0-or-later
use ucc_hardware::requests::*;

#[test]
fn test_ioctl_request_codes_match_driver_abi() {
    // General
    assert_eq!(R_MOD_VERSION, 0x8008ec00, "R_MOD_VERSION mismatch");
    assert_eq!(R_HWCHECK_CL, 0x8008ec05, "R_HWCHECK_CL mismatch");
    assert_eq!(R_HWCHECK_UW, 0x8008ec06, "R_HWCHECK_UW mismatch");

    // Clevo interface - Read
    assert_eq!(R_CL_HW_IF_STR, 0x8008ed00, "R_CL_HW_IF_STR mismatch");
    assert_eq!(R_CL_FANINFO1, 0x8008ed10, "R_CL_FANINFO1 mismatch");
    assert_eq!(R_CL_FANINFO2, 0x8008ed11, "R_CL_FANINFO2 mismatch");
    assert_eq!(R_CL_FANINFO3, 0x8008ed12, "R_CL_FANINFO3 mismatch");
    assert_eq!(R_CL_WEBCAM_SW, 0x8008ed13, "R_CL_WEBCAM_SW mismatch");
    assert_eq!(
        R_CL_FLIGHTMODE_SW, 0x8008ed14,
        "R_CL_FLIGHTMODE_SW mismatch"
    );
    assert_eq!(R_CL_TOUCHPAD_SW, 0x8008ed15, "R_CL_TOUCHPAD_SW mismatch");

    // Clevo interface - Write
    assert_eq!(W_CL_FANSPEED, 0x4008ee10, "W_CL_FANSPEED mismatch");
    assert_eq!(W_CL_FANAUTO, 0x4008ee11, "W_CL_FANAUTO mismatch");
    assert_eq!(W_CL_WEBCAM_SW, 0x4008ee12, "W_CL_WEBCAM_SW mismatch");
    assert_eq!(
        W_CL_FLIGHTMODE_SW, 0x4008ee13,
        "W_CL_FLIGHTMODE_SW mismatch"
    );
    assert_eq!(W_CL_TOUCHPAD_SW, 0x4008ee14, "W_CL_TOUCHPAD_SW mismatch");
    assert_eq!(W_CL_PERF_PROFILE, 0x4008ee15, "W_CL_PERF_PROFILE mismatch");

    // Uniwill interface - Read
    assert_eq!(R_UW_HW_IF_STR, 0x8008ef00, "R_UW_HW_IF_STR mismatch");
    assert_eq!(R_UW_MODEL_ID, 0x8008ef01, "R_UW_MODEL_ID mismatch");
    assert_eq!(R_UW_FANSPEED, 0x8008ef10, "R_UW_FANSPEED mismatch");
    assert_eq!(R_UW_FANSPEED2, 0x8008ef11, "R_UW_FANSPEED2 mismatch");
    assert_eq!(R_UW_FAN_TEMP, 0x8008ef12, "R_UW_FAN_TEMP mismatch");
    assert_eq!(R_UW_FAN_TEMP2, 0x8008ef13, "R_UW_FAN_TEMP2 mismatch");
    assert_eq!(R_UW_MODE, 0x8008ef14, "R_UW_MODE mismatch");
    assert_eq!(R_UW_MODE_ENABLE, 0x8008ef15, "R_UW_MODE_ENABLE mismatch");
    assert_eq!(
        R_UW_FANS_OFF_AVAILABLE, 0x8008ef16,
        "R_UW_FANS_OFF_AVAILABLE mismatch"
    );
    assert_eq!(
        R_UW_FANS_MIN_SPEED, 0x8008ef17,
        "R_UW_FANS_MIN_SPEED mismatch"
    );
    assert_eq!(R_UW_TDP0, 0x8008ef18, "R_UW_TDP0 mismatch");
    assert_eq!(R_UW_TDP1, 0x8008ef19, "R_UW_TDP1 mismatch");
    assert_eq!(R_UW_TDP2, 0x8008ef1a, "R_UW_TDP2 mismatch");
    assert_eq!(R_UW_TDP0_MIN, 0x8008ef1b, "R_UW_TDP0_MIN mismatch");
    assert_eq!(R_UW_TDP1_MIN, 0x8008ef1c, "R_UW_TDP1_MIN mismatch");
    assert_eq!(R_UW_TDP2_MIN, 0x8008ef1d, "R_UW_TDP2_MIN mismatch");
    assert_eq!(R_UW_TDP0_MAX, 0x8008ef1e, "R_UW_TDP0_MAX mismatch");
    assert_eq!(R_UW_TDP1_MAX, 0x8008ef1f, "R_UW_TDP1_MAX mismatch");
    assert_eq!(R_UW_TDP2_MAX, 0x8008ef20, "R_UW_TDP2_MAX mismatch");
    assert_eq!(
        R_UW_PROFS_AVAILABLE, 0x8008ef21,
        "R_UW_PROFS_AVAILABLE mismatch"
    );

    // Uniwill interface - Write
    assert_eq!(W_UW_FANSPEED, 0x4008f010, "W_UW_FANSPEED mismatch");
    assert_eq!(W_UW_FANSPEED2, 0x4008f011, "W_UW_FANSPEED2 mismatch");
    assert_eq!(W_UW_MODE, 0x4008f012, "W_UW_MODE mismatch");
    assert_eq!(W_UW_MODE_ENABLE, 0x4008f013, "W_UW_MODE_ENABLE mismatch");
    assert_eq!(W_UW_FANAUTO, 0x0000f014, "W_UW_FANAUTO mismatch");
    assert_eq!(W_UW_TDP0, 0x4008f015, "W_UW_TDP0 mismatch");
    assert_eq!(W_UW_TDP1, 0x4008f016, "W_UW_TDP1 mismatch");
    assert_eq!(W_UW_TDP2, 0x4008f017, "W_UW_TDP2 mismatch");
    assert_eq!(W_UW_PERF_PROF, 0x4008f018, "W_UW_PERF_PROF mismatch");
}

#[test]
fn test_pointer_size_encoding() {
    // Verify that all read/write ioctls encode 8 bytes (pointer size on 64-bit Linux)
    // and not 4 bytes (size of i32).
    let extract_size = |req: u64| -> u64 { (req >> 16) & 0x3fff };

    assert_eq!(extract_size(R_UW_FANSPEED), 8);
    assert_eq!(extract_size(W_UW_FANSPEED), 8);
    assert_eq!(extract_size(R_MOD_VERSION), 8);
    assert_eq!(extract_size(W_UW_FANAUTO), 0); // _IO has 0 size
}

#[test]
fn test_version_buffer_len_and_utf8_conversion() {
    use std::ffi::CStr;
    assert_eq!(ucc_hardware::ioctl::TuxedoIoDevice::VERSION_BUFFER_LEN, 20);

    // Buffer with NUL
    let buf_nul = b"1.2.3\0garbage";
    let c = CStr::from_bytes_until_nul(buf_nul).unwrap();
    assert_eq!(c.to_str().unwrap(), "1.2.3");

    // Buffer without NUL (valid UTF-8)
    let buf_no_nul = b"1.2.3.4.5.6.7.8.9.0";
    let s = match CStr::from_bytes_until_nul(buf_no_nul) {
        Ok(c) => c.to_str().unwrap().to_string(),
        Err(_) => std::str::from_utf8(buf_no_nul)
            .unwrap()
            .trim_end_matches('\0')
            .to_string(),
    };
    assert_eq!(s, "1.2.3.4.5.6.7.8.9.0");
}

#[cfg(unix)]
#[test]
fn cpp_header_ioctl_abi_matches_rust_byte_for_byte() {
    use std::path::PathBuf;
    use std::process::Command;

    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let include_dir = manifest_dir
        .join("../../uccd/3rdparty/tuxedo_io_lib")
        .canonicalize()
        .expect("tuxedo_io_ioctl.h include dir must exist");
    assert!(include_dir.join("tuxedo_io_ioctl.h").is_file());

    let rust_table: &[(&str, u64)] = &[
        ("R_MOD_VERSION", R_MOD_VERSION),
        ("R_HWCHECK_CL", R_HWCHECK_CL),
        ("R_HWCHECK_UW", R_HWCHECK_UW),
        ("R_CL_HW_IF_STR", R_CL_HW_IF_STR),
        ("R_CL_FANINFO1", R_CL_FANINFO1),
        ("R_CL_FANINFO2", R_CL_FANINFO2),
        ("R_CL_FANINFO3", R_CL_FANINFO3),
        ("R_CL_WEBCAM_SW", R_CL_WEBCAM_SW),
        ("R_CL_FLIGHTMODE_SW", R_CL_FLIGHTMODE_SW),
        ("R_CL_TOUCHPAD_SW", R_CL_TOUCHPAD_SW),
        ("W_CL_FANSPEED", W_CL_FANSPEED),
        ("W_CL_FANAUTO", W_CL_FANAUTO),
        ("W_CL_WEBCAM_SW", W_CL_WEBCAM_SW),
        ("W_CL_FLIGHTMODE_SW", W_CL_FLIGHTMODE_SW),
        ("W_CL_TOUCHPAD_SW", W_CL_TOUCHPAD_SW),
        ("W_CL_PERF_PROFILE", W_CL_PERF_PROFILE),
        ("R_UW_HW_IF_STR", R_UW_HW_IF_STR),
        ("R_UW_MODEL_ID", R_UW_MODEL_ID),
        ("R_UW_FANSPEED", R_UW_FANSPEED),
        ("R_UW_FANSPEED2", R_UW_FANSPEED2),
        ("R_UW_FAN_TEMP", R_UW_FAN_TEMP),
        ("R_UW_FAN_TEMP2", R_UW_FAN_TEMP2),
        ("R_UW_MODE", R_UW_MODE),
        ("R_UW_MODE_ENABLE", R_UW_MODE_ENABLE),
        ("R_UW_FANS_OFF_AVAILABLE", R_UW_FANS_OFF_AVAILABLE),
        ("R_UW_FANS_MIN_SPEED", R_UW_FANS_MIN_SPEED),
        ("R_UW_TDP0", R_UW_TDP0),
        ("R_UW_TDP1", R_UW_TDP1),
        ("R_UW_TDP2", R_UW_TDP2),
        ("R_UW_TDP0_MIN", R_UW_TDP0_MIN),
        ("R_UW_TDP1_MIN", R_UW_TDP1_MIN),
        ("R_UW_TDP2_MIN", R_UW_TDP2_MIN),
        ("R_UW_TDP0_MAX", R_UW_TDP0_MAX),
        ("R_UW_TDP1_MAX", R_UW_TDP1_MAX),
        ("R_UW_TDP2_MAX", R_UW_TDP2_MAX),
        ("R_UW_PROFS_AVAILABLE", R_UW_PROFS_AVAILABLE),
        ("W_UW_FANSPEED", W_UW_FANSPEED),
        ("W_UW_FANSPEED2", W_UW_FANSPEED2),
        ("W_UW_MODE", W_UW_MODE),
        ("W_UW_MODE_ENABLE", W_UW_MODE_ENABLE),
        ("W_UW_FANAUTO", W_UW_FANAUTO),
        ("W_UW_TDP0", W_UW_TDP0),
        ("W_UW_TDP1", W_UW_TDP1),
        ("W_UW_TDP2", W_UW_TDP2),
        ("W_UW_PERF_PROF", W_UW_PERF_PROF),
    ];

    let mut cpp = String::from(
        "#include <cstdint>\n\
         #include <cstdio>\n\
         #include <sys/ioctl.h>\n\
         #include \"tuxedo_io_ioctl.h\"\n\
         int main() {\n\
           std::printf(\"PTR_SIZE=%zu\\n\", sizeof(int32_t*));\n",
    );
    for (name, _) in rust_table {
        cpp.push_str(&format!(
            "  std::printf(\"{name}=0x%llx\\n\", static_cast<unsigned long long>(static_cast<uint32_t>({name})));\n"
        ));
    }
    cpp.push_str("  return 0;\n}\n");

    let tag = format!("ucc_ioctl_abi_{}", std::process::id());
    let src_path = std::env::temp_dir().join(format!("{tag}.cpp"));
    let bin_path = std::env::temp_dir().join(&tag);
    std::fs::write(&src_path, &cpp).unwrap();

    struct Cleanup(PathBuf, PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
            let _ = std::fs::remove_file(&self.1);
        }
    }
    let _cleanup = Cleanup(src_path.clone(), bin_path.clone());

    let compile = Command::new("c++")
        .arg("-std=c++17")
        .arg("-I")
        .arg(&include_dir)
        .arg(&src_path)
        .arg("-o")
        .arg(&bin_path)
        .output()
        .expect("C++ compiler (c++) must be available for ioctl ABI verification");
    assert!(
        compile.status.success(),
        "C++ reference compile failed: {}",
        String::from_utf8_lossy(&compile.stderr)
    );

    let run = Command::new(&bin_path)
        .output()
        .expect("Failed to execute C++ ioctl reference binary");
    assert!(run.status.success());

    let stdout = String::from_utf8(run.stdout).unwrap();
    let mut parsed = std::collections::HashMap::new();
    for line in stdout.lines() {
        if let Some((k, v)) = line.split_once('=') {
            parsed.insert(k.to_string(), v.to_string());
        }
    }
    assert_eq!(
        parsed.get("PTR_SIZE").map(String::as_str),
        Some("8"),
        "Expected 64-bit pointer size in ABI harness"
    );
    for (name, rust_val) in rust_table {
        let cpp_hex = parsed
            .get(*name)
            .unwrap_or_else(|| panic!("Missing macro {name} in C++ harness output"));
        let rust_hex = format!("0x{rust_val:x}");
        assert_eq!(
            cpp_hex, &rust_hex,
            "ABI mismatch for {name}: C++={cpp_hex} Rust={rust_hex}"
        );
    }
}

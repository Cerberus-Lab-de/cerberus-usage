//! The installer does not bring the Visual C++ runtime along, so the shipped exes must not need it.

#[test]
fn shipped_exes_do_not_need_the_visual_cpp_runtime() {
    for exe in [env!("CARGO_BIN_EXE_cerberus-usage"), env!("CARGO_BIN_EXE_cerberus-usage-statusline")] {
        let bytes = std::fs::read(exe).unwrap().to_ascii_lowercase();
        // The name stands in the import table of an exe that loads the DLL.
        let needed = bytes.windows(12).any(|w| w == b"vcruntime140");
        assert!(!needed, "{exe} needs VCRUNTIME140.dll");
    }
}

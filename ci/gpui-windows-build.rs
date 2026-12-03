// Replacement build script for gpui-pre-windows, used by ci/windows.Dockerfile.
//
// The original compiles the HLSL shaders with fxc.exe only when the build host is Windows, so
// a cross build from Linux has no `shaders_bytes.rs`. This one decides by the target and runs
// the command in GPUI_FXC (fxc.exe under Wine), with the same arguments and output.
use std::{env, fs, path::Path, path::PathBuf, process::Command};

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=GPUI_FXC");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows")
        || env::var_os("CARGO_CFG_DEBUG_ASSERTIONS").is_some()
    {
        return;
    }
    let shader = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap()).join("src/shaders.hlsl");
    let out = PathBuf::from(env::var("OUT_DIR").unwrap());
    let fxc = env::var("GPUI_FXC").expect("GPUI_FXC must name a command that runs fxc.exe");
    println!("cargo:rerun-if-changed={}", shader.display());
    // Wine sees the Linux root as drive Z:.
    let win = |p: &Path| format!("Z:{}", p.display().to_string().replace('/', "\\"));
    let mut rust = String::new();
    for module in [
        "quad",
        "opaque_quad",
        "shadow",
        "path_tile",
        "underline",
        "monochrome_sprite",
        "subpixel_sprite",
        "polychrome_sprite",
    ] {
        for (stage, profile, suffix) in [("vertex", "vs_4_1", "VERTEX"), ("fragment", "ps_4_1", "FRAGMENT")] {
            let header = out.join(format!("{module}_{stage}.h"));
            let name = format!("{}_{suffix}_BYTES", module.to_uppercase());
            let status = Command::new(&fxc)
                .args(["-nologo", "-T", profile, "-E", &format!("{module}_{stage}"), "-Fh"])
                .arg(win(&header))
                .args(["-Vn", &name, "-O3"])
                .arg(win(&shader))
                .status()
                .expect("cannot run GPUI_FXC");
            assert!(status.success(), "fxc failed for {module}_{stage}");
            let text = fs::read_to_string(&header).unwrap();
            let array = &text[text.find("const BYTE").unwrap()..];
            let value = array[array.find('=').unwrap() + 1..].trim();
            rust += &format!("const {name}: &[u8] = &{}\n", value.replace('{', "[").replace('}', "]"));
        }
    }
    fs::write(out.join("shaders_bytes.rs"), rust).unwrap();
}

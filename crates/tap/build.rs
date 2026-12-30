//! Compiles the kernel's programs. It takes clang, and the headers of libbpf (Debian and Ubuntu: `clang libbpf-dev`).
use std::path::PathBuf;
use std::process::Command;

fn main() {
    let out = PathBuf::from(std::env::var("OUT_DIR").expect("cargo gives one"));
    println!("cargo:rerun-if-changed=bpf");
    for program in ["cut", "fork"] {
        let made = Command::new("clang")
            .args(["-O2", "-g", "-Wall", "-Werror", "-target", "bpf"])
            .arg("-I/usr/include/x86_64-linux-gnu")
            .args(["-c", &format!("bpf/{program}.bpf.c"), "-o"])
            .arg(out.join(format!("{program}.o")))
            .status();
        assert!(made.is_ok_and(|status| status.success()), "clang could not compile bpf/{program}.bpf.c");
    }
}

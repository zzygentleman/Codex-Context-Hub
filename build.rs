use std::{
    env,
    path::{Path, PathBuf},
    process::Command,
};

fn fallback_windres() -> Option<PathBuf> {
    let program_data = env::var_os("ProgramData")?;
    let path = PathBuf::from(program_data).join("mingw64").join("bin").join("windres.exe");
    path.is_file().then_some(path)
}

fn compile_resource(root: &Path, output: &Path) -> Result<(), String> {
    let rc = root.join("assets").join("app.rc");
    let include = root.join("assets");
    let mut candidates = vec![PathBuf::from("windres")];
    if let Some(configured) = env::var_os("WINDRES") {
        candidates.insert(0, PathBuf::from(configured));
    }
    if let Some(fallback) = fallback_windres() {
        candidates.push(fallback);
    }
    let mut last_error = String::new();
    for compiler in candidates {
        let result = Command::new(&compiler)
            .arg("--input")
            .arg(&rc)
            .arg("--output")
            .arg(output)
            .arg("--include-dir")
            .arg(&include)
            .arg("--output-format=coff")
            .arg("--target=pe-x86-64")
            .status();
        match result {
            Ok(status) if status.success() => return Ok(()),
            Ok(status) => last_error = format!("{} exited with {status}", compiler.display()),
            Err(error) => last_error = format!("{}: {error}", compiler.display()),
        }
    }
    Err(last_error)
}

fn main() {
    println!("cargo:rerun-if-changed=assets/app.rc");
    println!("cargo:rerun-if-changed=assets/icon.ico");
    println!("cargo:rerun-if-env-changed=WINDRES");

    let root = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").expect("manifest directory"));
    let output = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR")).join("app-resource.o");
    if let Err(error) = compile_resource(&root, &output) {
        panic!("failed to compile Windows icon/version resource: {error}");
    }
    println!("cargo:rustc-link-arg={}", output.display());
}

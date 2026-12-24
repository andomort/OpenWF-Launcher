fn main() {
    // Tauri compiles these files into the Windows resource library. Tell Cargo
    // to rerun this build script so a fresh icon is embedded after icon changes.
    println!("cargo:rerun-if-changed=icons/icon.ico");
    println!("cargo:rerun-if-changed=icons/32x32.png");
    println!("cargo:rerun-if-changed=icons/128x128.png");
    println!("cargo:rerun-if-changed=icons/128x128@2x.png");
    tauri_build::build();
}

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=Cargo.toml");
    winresource::WindowsResource::new()
        .set("ProductName", "AutoBackup")
        .set("FileDescription", "AutoBackup")
        .compile()
        .expect("Windows リソースの生成に失敗しました");
}

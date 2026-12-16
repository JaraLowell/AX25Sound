fn main() -> std::io::Result<()> {
    println!("cargo:rerun-if-changed=ax25sound.ico");
    println!("cargo:rerun-if-changed=Cargo.toml");

    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        winresource::WindowsResource::new()
            .set_icon("ax25sound.ico")
            .compile()?;
    }

    Ok(())
}

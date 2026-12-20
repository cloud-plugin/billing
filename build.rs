fn main() -> Result<(), Box<dyn std::error::Error>> {
    println!("cargo:rerun-if-changed=proto/billing.proto");
    tonic_prost_build::configure()
        .skip_debug([
            ".spitzli.billing.v1.Request",
            ".spitzli.billing.v1.Response",
        ])
        .compile_protos(&["proto/billing.proto"], &["proto"])?;
    Ok(())
}

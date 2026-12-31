fn main() -> Result<(), Box<dyn std::error::Error>> {
    let schema = "opnsense/v1/management.proto";
    println!("cargo:rerun-if-changed={schema}");
    tonic_prost_build::configure().compile_protos(&[schema], &["."])?;
    Ok(())
}

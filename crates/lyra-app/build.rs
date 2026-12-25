/// Puts Lyra's icon and name into the Windows executable.
fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    #[cfg(windows)]
    {
        let icon = "../../packaging/windows/lyra.ico";
        println!("cargo::rerun-if-changed={icon}");
        winresource::WindowsResource::new()
            .set_icon(icon)
            .set("FileDescription", "Lyra")
            .set("ProductName", "Lyra")
            .compile()
            .expect("the resource compiler of the Windows SDK");
    }
}

fn main() {
    #[cfg(windows)]
    {
        let mut res = winresource::WindowsResource::new();
        res.set_icon("assets/pongo.ico");
        res.set("ProductName", "Pongo Screen Mirroring");
        res.set("FileDescription", "Pongo Screen Mirroring");
        if let Err(err) = res.compile() {
            println!("cargo:warning=Failed embedding Windows icon: {err}");
        }
        println!("cargo:rerun-if-changed=assets/pongo.ico");
    }
}

//! Gives the Windows program its icon and name, which Explorer, shortcuts and Task Manager show.

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=icons/icon.ico");
    #[cfg(windows)]
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let icon = std::env::current_dir().unwrap().join("icons").join("icon.ico");
        let mut resource = winresource::WindowsResource::new();
        resource.set_icon(icon.to_str().expect("the path is not Unicode"));
        resource.set("FileDescription", "DeskPincer").set("ProductName", "DeskPincer");
        // It passes this folder to windres, which fails if there is a space in it. The full path
        // of the icon makes it unnecessary.
        std::env::set_var("CARGO_MANIFEST_DIR", ".");
        resource.compile().expect("could not add the icon to the program");
    }
}

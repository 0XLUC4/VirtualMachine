//! Gives the Windows executable its icon (resource 1, which the windows load too).

fn main() {
    #[cfg(windows)]
    {
        let mut resource = winresource::WindowsResource::new();
        resource.set_icon("assets/app.ico");
        if let Err(err) = resource.compile() {
            println!("cargo:warning=no application icon: {err}");
        }
    }
}

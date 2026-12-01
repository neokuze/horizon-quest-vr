//! Android executes this launcher from nativeLibraryDir and maps the downloaded JRE as libraries.
#[cfg(target_os = "android")]
fn launch() -> Result<i32, Box<dyn std::error::Error>> {
    use std::ffi::{c_char, c_int, CStr, CString};
    use std::os::unix::ffi::OsStrExt;
    use std::path::PathBuf;
    use std::ptr::null;

    type Launch = unsafe extern "C" fn(
        c_int,
        *mut *mut c_char,
        c_int,
        *const *const c_char,
        c_int,
        *const *const c_char,
        *const c_char,
        *const c_char,
        *const c_char,
        *const c_char,
        u8,
        u8,
        u8,
        c_int,
    ) -> c_int;

    let home = PathBuf::from(std::env::var_os("JAVA_HOME").ok_or("JAVA_HOME is required")?);
    let jli = CString::new(home.join("lib/libjli.so").as_os_str().as_bytes())?;
    let program = home.join("bin/java").into_os_string();
    let mut args = std::iter::once(program)
        .chain(std::env::args_os().skip(1))
        .map(|arg| CString::new(arg.as_bytes()).map(CString::into_bytes_with_nul))
        .collect::<Result<Vec<_>, _>>()?;
    let argc = c_int::try_from(args.len())?;
    let mut argv: Vec<_> = args.iter_mut().map(|arg| arg.as_mut_ptr().cast()).collect();
    argv.push(std::ptr::null_mut());

    // This is a fresh executable with no ART or signal handlers to reset. Bionic has
    // already read LD_LIBRARY_PATH and JLI loads libjvm itself from the selected runtime.
    unsafe {
        let lib = libc::dlopen(jli.as_ptr(), libc::RTLD_NOW | libc::RTLD_GLOBAL);
        let symbol = if lib.is_null() {
            std::ptr::null_mut()
        } else {
            libc::dlsym(lib, c"JLI_Launch".as_ptr())
        };
        if symbol.is_null() {
            let err = libc::dlerror();
            return Err(if err.is_null() {
                "JLI_Launch is missing".into()
            } else {
                CStr::from_ptr(err).to_string_lossy().into_owned().into()
            });
        }
        let launch: Launch = std::mem::transmute(symbol);
        Ok(launch(
            argc,
            argv.as_mut_ptr(),
            0,
            null(),
            0,
            null(),
            c"25.0.5-internal".as_ptr(),
            c"25".as_ptr(),
            c"java".as_ptr(),
            c"openjdk".as_ptr(),
            0,
            1,
            0,
            0,
        ))
    }
}

fn main() {
    #[cfg(target_os = "android")]
    match launch() {
        Ok(code) => std::process::exit(code),
        Err(error) => {
            eprintln!("horizon-java: {error}");
            std::process::exit(1);
        }
    }
    #[cfg(not(target_os = "android"))]
    {
        eprintln!("horizon-java requires Android");
        std::process::exit(1);
    }
}

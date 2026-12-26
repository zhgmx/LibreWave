fn main() {
    let Ok(arguments) =
        std::env::args_os().map(std::ffi::OsString::into_string).collect::<Result<Vec<_>, _>>()
    else {
        eprintln!("error: command arguments must be UTF-8");
        std::process::exit(2);
    };
    let mut output = std::io::stdout().lock();
    let mut errors = std::io::stderr().lock();
    match librewavectl::run_default(arguments, &mut output, &mut errors) {
        Ok(0) => {}
        Ok(code) => std::process::exit(code),
        Err(error) => {
            eprintln!("librewavectl: {error}");
            std::process::exit(1);
        }
    }
}

//! 控制台入口。
fn main() {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let code = jchocr::jchocr::run(&args);
    if code != 0 {
        std::process::exit(code);
    }
}

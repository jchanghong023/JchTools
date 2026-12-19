//! 控制台入口；正式构建连接统一后台中的共享运行时。
fn main() {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let code = if cfg!(feature = "test-hooks")
        && args.first().is_some_and(|arg| arg == "--xberg-broker")
    {
        let _flush_on_unwind = jchtools_foundation::logging::init_for_process();
        let result = jchtools_xberg::xberg_runtime::serve();
        if result.is_err() {
            tracing::error!(
                event = "application_failed",
                component = "xberg_broker",
                stage = "serve",
                error_type = "broker_failure",
                exit_code = 1,
                "共享代理异常退出"
            );
        }
        jchtools_foundation::logging::flush_before_exit();
        i32::from(result.is_err())
    } else {
        jchocr::jchocr::run(&args)
    };
    if code != 0 {
        std::process::exit(code);
    }
}

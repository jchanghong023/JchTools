/// 前台与后台原生界面共用 Fluent 样式及 Slint 语言版本。
pub(crate) fn compiler_configuration() -> slint_build::CompilerConfiguration {
    slint_build::CompilerConfiguration::new()
        .with_style("fluent".into())
        .with_edition((1, 19))
}

pub mod markdown;
pub mod markdown_assets;
pub mod markdown_document;

mod engine {
    #[cfg(test)]
    pub(crate) use super::engine_tests::request;
    #[cfg(not(test))]
    pub(crate) use jchtools_xberg::xberg_runtime::request;
}

#[cfg(test)]
mod engine_tests;

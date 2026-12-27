pub mod markdown;
pub mod markdown_document;

mod engine {
    #[cfg(test)]
    pub(crate) use super::engine_tests::{check_capabilities, request};
    #[cfg(not(test))]
    pub(crate) use jchtools_xberg::xberg_runtime::{check_capabilities, request};
}

#[cfg(test)]
mod engine_tests;

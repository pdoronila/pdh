//! The `pdh:core@0.1.0` WIT package and wasmtime host bindings for its worlds.
//!
//! `pdh:core/types` and `pdh:core/host` are generated once (in [`tool`]) and
//! shared by every world, so a host implements the `host` interface once.

/// Directory holding the WIT package, for guests and tests.
pub const WIT_DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/wit");

/// `world tool-plugin`; also home of the shared `types` and `host` bindings.
pub mod tool {
    wasmtime::component::bindgen!({
        path: "wit",
        world: "tool-plugin",
        exports: { default: async },
    });
}

pub use tool::pdh::core::{host, types};

macro_rules! world {
    ($module:ident, $world:literal) => {
        #[doc = concat!("`world ", $world, "`.")]
        pub mod $module {
            wasmtime::component::bindgen!({
                path: "wit",
                world: $world,
                exports: { default: async },
                with: {
                    "pdh:core/types": crate::tool::pdh::core::types,
                    "pdh:core/host": crate::tool::pdh::core::host,
                },
            });
        }
    };
}

world!(model, "model-plugin");
world!(policy, "policy-plugin");
world!(agent_loop, "loop-plugin");
world!(ui, "ui-plugin");
world!(prompt, "prompt-plugin");
world!(command, "command-plugin");
world!(service, "service-plugin");

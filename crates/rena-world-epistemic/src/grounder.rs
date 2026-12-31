use crate::grounder_exec::{apply_action_impl, apply_action_in_world_impl, ground_actions_impl};
use crate::patch_validate::validate_patch_impl;
use rena_world_spi::{
    ActionGrounder, ActionInvocation, ActionSchema, ActorView, GroundedAction, MechanismPatch,
    PatchValidationReport, PluginKind, PluginManifest, RenaPlugin, SpiResult, WorldDelta,
    WorldView, PLUGIN_CONTRACT_V1,
};

/// Dynamic parameterized action grounder & patch validator implementing SPI `ActionGrounder`.
#[derive(Debug, Default, Clone, Copy)]
pub struct DefaultActionGrounder;

impl RenaPlugin for DefaultActionGrounder {
    fn manifest(&self) -> PluginManifest {
        PluginManifest {
            contract: PLUGIN_CONTRACT_V1.into(),
            id: "rena.epistemic.grounder".into(),
            group: "epistemic".into(),
            version: "v1".into(),
            kind: PluginKind::Capability,
            summary: "Dynamic parameterized action grounder and Tier-2 MechanismPatch validator"
                .into(),
            capabilities: vec!["action-grounder".into()],
            dependencies: Vec::new(),
        }
    }
}

impl ActionGrounder for DefaultActionGrounder {
    fn ground_actions(
        &self,
        actor_view: &ActorView,
        schemas: &[ActionSchema],
    ) -> SpiResult<Vec<GroundedAction>> {
        ground_actions_impl(actor_view, schemas)
    }

    fn apply_action(
        &self,
        actor_view: &ActorView,
        invocation: &ActionInvocation,
        schemas: &[ActionSchema],
    ) -> SpiResult<WorldDelta> {
        apply_action_impl(actor_view, invocation, schemas)
    }

    fn apply_action_in_world(
        &self,
        world_view: &dyn WorldView,
        actor_view: &ActorView,
        invocation: &ActionInvocation,
        schemas: &[ActionSchema],
    ) -> SpiResult<WorldDelta> {
        apply_action_in_world_impl(world_view, actor_view, invocation, schemas)
    }

    fn validate_patch(
        &self,
        _view: &dyn WorldView,
        patch: &MechanismPatch,
    ) -> SpiResult<PatchValidationReport> {
        validate_patch_impl(patch)
    }
}

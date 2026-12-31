//! UI transport security options preserved after removing the legacy SD worker coordinator.
use clap::Args;
use std::error::Error;

#[derive(Args, Clone, Default)]
pub(crate) struct UiOptions {
    /// TLS反向代理后的公开UI Origin，例如https://ops.example
    #[arg(long)]
    pub ui_public_origin: Option<String>,
}

impl UiOptions {
    pub(crate) fn prepare(&self) -> Result<Option<String>, Box<dyn Error>> {
        if let Some(origin) = self.ui_public_origin.as_deref() {
            let normalized = rena_fuseki::ui_security::validate_public_origin(origin)?;
            return Ok(Some(normalized));
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ui_origin_disabled_passes_and_rejects_bad_proxy_origin() {
        assert_eq!(UiOptions::default().prepare().unwrap(), None);
        let bad = UiOptions {
            ui_public_origin: Some("https://user:secret@example".into()),
        };
        assert!(bad.prepare().is_err());
        let good = UiOptions {
            ui_public_origin: Some("https://OPS.example:443/".into()),
        };
        assert_eq!(
            good.prepare().unwrap().as_deref(),
            Some("https://ops.example")
        );
    }
}

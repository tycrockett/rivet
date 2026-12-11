use super::*;

/// Protocol-specific driver plugged into [`LocalClient`].
///
/// Each supported harness protocol (ACP JSON-RPC, Claude `stream-json`, Rho RPC)
/// implements this trait so [`LocalClient`] stays protocol-agnostic and owns only
/// stdio transport, subprocess lifecycle, and shared session/capability state.
pub(super) trait HarnessAdapter: Send + Sync {
    fn on_spawn(&self, client: &LocalClient) -> Result<(), String>;
    fn send_prompt_blocks(&self, client: &LocalClient, blocks: &[PromptBlock]) -> Result<(), String>;
    fn steer_prompt_blocks(&self, client: &LocalClient, blocks: &[PromptBlock]) -> Result<(), String>;
    fn cancel(&self, client: &LocalClient);
    fn set_mode(&self, client: &LocalClient, mode_id: &str) -> Result<(), String>;
    fn set_model(&self, client: &LocalClient, config_id: Option<&str>, model_id: &str) -> Result<(), String>;
    fn set_config_option(&self, client: &LocalClient, config_id: &str, value: &str) -> Result<(), String>;
    fn respond_permission(&self, client: &LocalClient, request_id: Value, option_id: Option<&str>);
    fn respond_elicitation(
        &self,
        client: &LocalClient,
        request_id: Value,
        action: &str,
        content: Option<Value>,
    );
    fn list_sessions(
        &self,
        client: &LocalClient,
        cwd: &str,
        cursor: Option<&str>,
    ) -> Result<crate::acp_sessions::SessionListPage, String>;
    fn reconnect_mcp(&self, _client: &LocalClient, _server_name: &str) -> Result<(), String> {
        Err("This agent does not support live MCP reconnect".into())
    }
    fn handle_message(&self, client: &LocalClient, msg: &Value, tx: &EventSender);
    fn on_close(&self) {}
}

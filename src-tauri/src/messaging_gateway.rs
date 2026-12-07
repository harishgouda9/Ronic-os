use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MessagingChannelConfig {
    pub id: String,
    pub name: String,
    pub enabled: bool,
    pub connection_state: String, // "connected" | "disconnected" | "pid_conflict"
    pub conflict_pid: Option<u32>,
    pub conflict_message: Option<String>,
    pub allowlisted_user_id: String,
    pub default_target_bot: String, // "@claude" | "@grokbot" | "@chatgpt" | "@hermes" | "@dots"
    pub allowed_bots: Vec<String>,
}

/// Stopping a process does not open a channel. The messaging screen connects a real listener.
#[tauri::command]
pub async fn reclaim_gateway_pid_and_connect(
    channel_id: String,
    _conflicting_pid: Option<u32>,
) -> Result<String, String> {
    Err(format!(
        "Stopping a process does not connect {channel_id}. Connect Telegram, Discord, Slack, or WhatsApp from the messaging screen."
    ))
}

/// Processes an incoming remote command from Telegram, WhatsApp, Discord, Slack, or Google Chat
/// STRICTLY enforcing the "Only If Connected & Allowlisted Sender" security rule.
#[tauri::command]
pub async fn dispatch_remote_messaging_command(
    channel_id: String,
    is_connected: bool,
    is_enabled: bool,
    sender_id: String,
    allowlisted_id: String,
    message_text: String,
    default_bot: String,
) -> Result<String, String> {
    dispatch_command(&channel_id, is_connected, is_enabled, &sender_id, &allowlisted_id, &message_text, &default_bot)
}

/// Pure firewall + routing core, separated from the Tauri command wrapper so
/// the security rules are unit-testable.
fn dispatch_command(
    channel_id: &str,
    is_connected: bool,
    is_enabled: bool,
    sender_id: &str,
    allowlisted_id: &str,
    message_text: &str,
    default_bot: &str,
) -> Result<String, String> {
    // 1. Strict "Only If Connected & Enabled" Gate
    if !is_connected || !is_enabled {
        return Err(format!(
            "DROPPED: Channel '{}' is not connected/enabled. Remote commands are strictly disabled until connected.",
            channel_id
        ));
    }

    // 2. Strict Owner ID Verification
    if sender_id.trim() != allowlisted_id.trim() {
        return Err(format!(
            "DROPPED: Unauthorized sender ID '{}' on {}.",
            sender_id, channel_id
        ));
    }

    // 3. Parse @bot mention or /slash command (e.g. "@grokbot ...", "@claude ...", "/screen", "/approve")
    let trimmed = message_text.trim();
    if trimmed.starts_with("/screen") {
        return Ok("Phone screenshot is not available. Open the desktop computer view.".into());
    }
    if trimmed.starts_with("/approve") {
        return Ok("This check does not sign a transaction. The phone owner reviews a pending id in the wallet queue.".into());
    }
    if trimmed.starts_with("/halt") {
        return Ok("This check does not flip the emergency halt. The connected phone owner sends /halt.".into());
    }

    let routed_bot = if trimmed.starts_with('@') {
        trimmed.split_whitespace().next().unwrap_or(default_bot)
    } else {
        default_bot
    };

    Ok(format!(
        "This check does not run the bot. A live {channel_id} message for {routed_bot} is handled by the gateway inbox."
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drops_commands_when_not_connected_or_disabled() {
        // Disconnected channel: dropped even with the right sender.
        assert!(dispatch_command("telegram", false, true, "6194820194", "6194820194", "/halt", "@claude").is_err());
        // Connected but disabled: dropped.
        assert!(dispatch_command("telegram", true, false, "6194820194", "6194820194", "/halt", "@claude").is_err());
        // Both off: dropped.
        assert!(dispatch_command("telegram", false, false, "6194820194", "6194820194", "/halt", "@claude").is_err());
    }

    #[test]
    fn drops_commands_from_non_allowlisted_sender() {
        let err = dispatch_command("whatsapp", true, true, "attacker-id", "6194820194", "/halt", "@claude").unwrap_err();
        assert!(err.contains("Unauthorized sender"));
    }

    #[test]
    fn routes_slash_commands_and_mentions_only_when_gated_in() {
        // Slash commands route when connected + enabled + allowlisted.
        let screen = dispatch_command("telegram", true, true, "6194820194", "6194820194", "/screen", "@claude").unwrap();
        assert!(screen.contains("desktop computer view"));
        assert!(!screen.to_ascii_lowercase().contains("captured"));
        let halt = dispatch_command("telegram", true, true, "6194820194", "6194820194", "/halt", "@claude").unwrap();
        assert!(halt.contains("does not flip"));
        let approve = dispatch_command("telegram", true, true, "6194820194", "6194820194", "/approve", "@claude").unwrap();
        assert!(!approve.to_ascii_lowercase().contains("signed"));
        // @mention overrides the default bot.
        let mention = dispatch_command("slack", true, true, "U01", "U01", "@grokbot scan trends", "@claude").unwrap();
        assert!(mention.contains("@grokbot"));
        // No mention falls back to the channel's default bot.
        let fallback = dispatch_command("slack", true, true, "U01", "U01", "fix src/main.rs", "@claude").unwrap();
        assert!(fallback.contains("@claude"));
    }
}

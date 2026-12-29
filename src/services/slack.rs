use std::collections::HashSet;
use std::sync::Arc;

use anyhow::{Context, Result};
use slack_morphism::prelude::*;
use tracing::info;

use crate::services::github::github_info::GitHubInfo;
use crate::services::github::github_inputs::GitHubInputs;

const SLACK_APPROVAL_APPROVE_ACTION_ID: &str = "slack-approval-approve";
const SLACK_APPROVAL_REJECT_ACTION_ID: &str = "slack-approval-reject";

pub async fn handle_slack_approval(
    github_info: &GitHubInfo,
    github_inputs: &GitHubInputs,
) -> Result<()> {
    let client = Arc::new(SlackClient::new(
        SlackClientHyperHttpsConnector::new().with_context(|| "Failed to create slack client")?,
    ));
    let token = SlackApiToken::new(github_inputs.bot_token.clone());
    let session = client.open_session(&token);

    let authorized_users = collect_authorized_users(&session, github_inputs)
        .await
        .with_context(|| "Failed to collect authorized users")?;

    let posted = post_message(
        &session,
        &github_inputs.channel_id,
        build_content(github_inputs, github_info),
    )
    .await?;

    anyhow::ensure!(
        !posted.channel.0.trim().is_empty() && !posted.ts.0.trim().is_empty(),
        "Slack returned an empty approval message identifier"
    );

    let listener_environment = Arc::new(
        SlackClientEventsListenerEnvironment::new(client.clone()).with_user_state(
            SlackApprovalActionState {
                channel_id: posted.channel,
                message_ts: posted.ts,
                api_token: token,
                authorized_users,
                // NOTE: Should authorize when user specifies the `authorized-users` or `authorized-groups`
                should_authorize: !github_inputs.authorized_users.is_empty()
                    || !github_inputs.authorized_groups.is_empty(),
            },
        ),
    );
    let socket_mode_callbacks = SlackSocketModeListenerCallbacks::new()
        .with_interaction_events(handle_slack_interaction_events);
    let socket_mode_listener = SlackClientSocketModeListener::new(
        &SlackClientSocketModeConfig::new(),
        listener_environment,
        socket_mode_callbacks,
    );
    socket_mode_listener
        .listen_for(&SlackApiToken::new(github_inputs.app_token.clone()))
        .await
        .with_context(|| "Failed to listen for slack socket mode. Have you enabled socket mode in your slack app?")?;
    socket_mode_listener.serve().await;

    Ok(())
}

struct SlackApprovalActionState {
    channel_id: SlackChannelId,
    message_ts: SlackTs,
    api_token: SlackApiToken,
    authorized_users: Vec<SlackUserId>,
    should_authorize: bool,
}

async fn handle_slack_interaction_events(
    event: SlackInteractionEvent,
    client: Arc<SlackHyperClient>,
    user_state: SlackClientEventsUserState,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let SlackInteractionEvent::BlockActions(event) = event else {
        return Ok(());
    };
    let user_state_read = user_state.read().await;
    let state = user_state_read
        .get_user_state::<SlackApprovalActionState>()
        .context("Failed to get slack approval action state")?;

    // Returning success acknowledges the event and keeps the listener running.
    let Some(response) = approval_response(state, event) else {
        return Ok(());
    };
    let session = client.open_session(&state.api_token);
    match response {
        ApprovalResponse::Unauthorized(text) => {
            post_message(
                &session,
                &state.channel_id,
                SlackMessageContent::new().with_text(text),
            )
            .await?;
            Ok(())
        }
        ApprovalResponse::Decided { blocks, exit_code } => {
            update_message(&session, &state.channel_id, blocks, &state.message_ts).await?;
            std::process::exit(exit_code);
        }
    }
}

enum ApprovalResponse {
    Unauthorized(String),
    Decided {
        blocks: Vec<SlackBlock>,
        exit_code: i32,
    },
}

fn approval_response(
    state: &SlackApprovalActionState,
    event: SlackInteractionBlockActionsEvent,
) -> Option<ApprovalResponse> {
    let SlackInteractionActionContainer::Message(container) = event.container else {
        return None;
    };
    if container.channel_id.as_ref()? != &state.channel_id
        || container.message_ts != state.message_ts
    {
        return None;
    }

    let user_id = event.user?.id;
    let message = event.message?;
    if user_id.0.trim().is_empty() || message.origin.ts != state.message_ts {
        return None;
    }
    let mut blocks = message.content.blocks?;
    let action = event.actions?.into_iter().next()?;
    let (verb, status, exit_code) = match action.action_id.0.as_str() {
        SLACK_APPROVAL_APPROVE_ACTION_ID => ("approve", "Approved", 0),
        SLACK_APPROVAL_REJECT_ACTION_ID => ("reject", "Rejected", 1),
        _ => return None,
    };

    if !is_authorized_user(&user_id, &state.authorized_users, state.should_authorize) {
        info!("User is not authorized to {verb}: {user_id}");
        return Some(ApprovalResponse::Unauthorized(format!(
            "You are not authorized to {verb} this action: {user_id}"
        )));
    }

    info!("User is authorized to {verb}: {user_id}");
    blocks.pop();
    blocks.push(SlackBlock::Section(SlackSectionBlock::new().with_text(
        md!(format!("{status} by {}", user_id.to_slack_format())),
    )));
    Some(ApprovalResponse::Decided { blocks, exit_code })
}

fn build_header(inputs: &GitHubInputs) -> String {
    let mut header = String::new();
    if !inputs.mention_to_users.is_empty() {
        header.push_str(
            &inputs
                .mention_to_users
                .iter()
                .map(|user| user.to_slack_format())
                .collect::<Vec<String>>()
                .join(" "),
        );
    }

    if !inputs.mention_to_groups.is_empty() {
        header.push_str(
            &inputs
                .mention_to_groups
                .iter()
                .map(|group| group.to_slack_format())
                .collect::<Vec<String>>()
                .join(" "),
        );
    }

    header
}

fn build_content(github_inputs: &GitHubInputs, github_info: &GitHubInfo) -> SlackMessageContent {
    SlackMessageContent::new().with_blocks(slack_blocks![
        some_into(SlackSectionBlock::new().with_text(md!(build_header(github_inputs)))),
        some_into(SlackSectionBlock::new().with_fields(vec![
            md!(format!("👤*Actor:*\n{}", github_info.github_actor)),
            md!(format!("📦*Repository:*\n{}", github_info.repository_url())),
            md!(format!("🚀*Action:*\n{}", github_info.action_url())),
            md!(format!("🆔*Run ID:*\n{}", github_info.github_run_id)),
            md!(format!("🔄*Workflow:*\n{}", github_info.github_workflow)),
            md!(format!("💻*Runner:*\n{}", github_info.runner_os))
        ])),
        some_into(SlackActionsBlock::new(slack_blocks!(
            some_into(
                SlackBlockButtonElement::new(pt!("✅Approve"))
                    .with_action_id(SLACK_APPROVAL_APPROVE_ACTION_ID.into())
                    .with_style(SlackBlockButtonStyle::Primary)
                    .with_value("approve".into())
            ),
            some_into(
                SlackBlockButtonElement::new(pt!("❌Reject"))
                    .with_action_id(SLACK_APPROVAL_REJECT_ACTION_ID.into())
                    .with_style(SlackBlockButtonStyle::Danger)
                    .with_value("reject".into())
            )
        )))
    ])
}

async fn fetch_user_ids_from_groups<SCHC>(
    session: &SlackClientSession<'_, SCHC>,
    authorized_groups: &Vec<SlackUserGroupId>,
) -> Result<Vec<SlackUserId>>
where
    SCHC: SlackClientHttpConnector + Send,
{
    let mut user_ids = vec![];

    for group in authorized_groups {
        let res = session
            .usergroups_users_list(&SlackApiUserGroupsUsersListRequest::new(SlackUserGroupId(
                group.to_string(),
            )))
            .await
            .with_context(|| format!("Failed to fetch user IDs from group. group: {group}"))?;
        user_ids.extend(res.users);
    }

    info!("User IDs from groups: {:?}", user_ids);

    Ok(user_ids)
}

async fn collect_authorized_users<SCHC>(
    session: &SlackClientSession<'_, SCHC>,
    github_inputs: &GitHubInputs,
) -> Result<Vec<SlackUserId>>
where
    SCHC: SlackClientHttpConnector + Send,
{
    let mut authorized_users: Vec<SlackUserId> = vec![];
    authorized_users.extend(github_inputs.authorized_users.clone());

    if !github_inputs.authorized_groups.is_empty() {
        let user_ids =
            fetch_user_ids_from_groups(session, &github_inputs.authorized_groups).await?;
        authorized_users.extend_from_slice(&user_ids);
    }

    // Remove duplicates
    let mut hash_set = HashSet::new();
    authorized_users.retain(|e| hash_set.insert(e.clone()));

    info!("Authorized users: {:?}", authorized_users);

    Ok(authorized_users)
}

fn is_authorized_user(
    user_id: &SlackUserId,
    authorized_users: &[SlackUserId],
    should_authorize: bool,
) -> bool {
    if !should_authorize {
        info!("Authorization skipped.");
        return true;
    }

    if authorized_users.is_empty() {
        info!("No authorized users.");
        return false;
    }

    authorized_users.contains(user_id)
}

async fn post_message<SDHC>(
    session: &SlackClientSession<'_, SDHC>,
    channel_id: &SlackChannelId,
    content: SlackMessageContent,
) -> Result<SlackApiChatPostMessageResponse>
where
    SDHC: SlackClientHttpConnector + Send,
{
    session
        .chat_post_message(&SlackApiChatPostMessageRequest::new(
            channel_id.clone(),
            content,
        ))
        .await
        .with_context(|| format!("Failed to post message. channel_id: {channel_id}"))
}

async fn update_message<SDHC>(
    session: &SlackClientSession<'_, SDHC>,
    channel_id: &SlackChannelId,
    blocks: Vec<SlackBlock>,
    ts: &SlackTs,
) -> Result<()>
where
    SDHC: SlackClientHttpConnector + Send,
{
    session
        .chat_update(&SlackApiChatUpdateRequest::new(
            channel_id.clone(),
            SlackMessageContent::new().with_blocks(blocks),
            ts.clone(),
        ))
        .await
        .with_context(
            || format!("Failed to update message. channel_id: {channel_id}, ts: {ts}",),
        )?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstest::rstest;

    #[rstest]
    #[case("U1", vec![], false, true)]
    #[case("U1", vec![], true, false)]
    #[case("U1", vec!["U2".into(), "U3".into()], true, false)]
    #[case("U1", vec!["U2".into(), "U1".into()], true, true)]
    fn test_is_authorized_user(
        #[case] user_id: &str,
        #[case] authorized_users: Vec<SlackUserId>,
        #[case] should_authorize: bool,
        #[case] expected: bool,
    ) {
        let actual = is_authorized_user(
            &SlackUserId::new(user_id.into()),
            &authorized_users,
            should_authorize,
        );
        assert_eq!(actual, expected);
    }

    const TS: &str = "1700000000.000002";
    const PREVIOUS_TS: &str = "1700000000.000001";

    fn state() -> SlackApprovalActionState {
        SlackApprovalActionState {
            channel_id: "C1".into(),
            message_ts: TS.into(),
            api_token: SlackApiToken::new("mock".into()),
            authorized_users: vec!["U1".into()],
            should_authorize: true,
        }
    }

    fn click(action: &str) -> SlackInteractionBlockActionsEvent {
        let container =
            SlackInteractionActionMessageContainer::new(TS.into()).with_channel_id("C1".into());
        SlackInteractionBlockActionsEvent::new(
            SlackBasicTeamInfo::new("T1".into()),
            "A1".into(),
            SlackInteractionActionContainer::Message(container),
            "trigger".into(),
        )
        .with_user(SlackBasicUserInfo::new("U1".into()))
        .with_message(SlackHistoryMessage::new(
            SlackMessageOrigin::new(TS.into()),
            SlackMessageContent::new()
                .with_blocks(vec![SlackBlock::Actions(SlackActionsBlock::new(vec![]))]),
            SlackMessageSender::new(),
            SlackParentMessageParams::new(),
        ))
        .with_actions(vec![SlackInteractionActionInfo::new(
            "button".into(),
            action.into(),
        )])
    }

    #[rstest]
    #[case(SLACK_APPROVAL_APPROVE_ACTION_ID, 0, "Approved")]
    #[case(SLACK_APPROVAL_REJECT_ACTION_ID, 1, "Rejected")]
    fn only_current_post_decides(
        #[case] action: &str,
        #[case] expected_code: i32,
        #[case] status: &str,
    ) {
        let state = state();
        for (channel, ts) in [("C2", TS), ("C1", PREVIOUS_TS), ("C1", "1700000001.000002")] {
            let mut other = click(action);
            other.container = SlackInteractionActionContainer::Message(
                SlackInteractionActionMessageContainer::new(ts.into())
                    .with_channel_id(channel.into()),
            );
            // Even a matching nested message cannot override the container.
            assert!(approval_response(&state, other.clone()).is_none());
            other.message.as_mut().unwrap().origin.ts = ts.into();
            assert!(approval_response(&state, other).is_none());
        }

        let Some(ApprovalResponse::Decided { blocks, exit_code }) =
            approval_response(&state, click(action))
        else {
            panic!("Expected the current post to complete after unrelated clicks");
        };
        assert_eq!(exit_code, expected_code);
        assert_eq!(
            blocks,
            vec![SlackBlock::Section(
                SlackSectionBlock::new().with_text(md!(format!("{status} by <@U1>")))
            )]
        );
    }

    #[rstest]
    #[case(SLACK_APPROVAL_APPROVE_ACTION_ID)]
    #[case(SLACK_APPROVAL_REJECT_ACTION_ID)]
    fn unauthorized_click_only_warns_on_current_post(#[case] action: &str) {
        let state = state();
        let mut event = click(action).with_user(SlackBasicUserInfo::new("U2".into()));
        assert!(matches!(
            approval_response(&state, event.clone()),
            Some(ApprovalResponse::Unauthorized(_))
        ));
        event.container = SlackInteractionActionContainer::Message(
            SlackInteractionActionMessageContainer::new(PREVIOUS_TS.into())
                .with_channel_id("C1".into()),
        );
        assert!(approval_response(&state, event).is_none());
    }

    #[tokio::test]
    async fn handler_acknowledges_previous_attempt_then_updates_only_current_post() {
        // The HTTPS-only connector rejects any API call to this HTTP endpoint.
        let connector = SlackClientHyperHttpsConnector::new()
            .unwrap()
            .with_slack_api_url("http://127.0.0.1");
        let client = Arc::new(SlackClient::new(connector));
        let environment =
            SlackClientEventsListenerEnvironment::new(client.clone()).with_user_state(state());

        for user in ["U1", "U2"] {
            let mut event = click(SLACK_APPROVAL_REJECT_ACTION_ID)
                .with_user(SlackBasicUserInfo::new(user.into()));
            event.container = SlackInteractionActionContainer::Message(
                SlackInteractionActionMessageContainer::new(PREVIOUS_TS.into())
                    .with_channel_id("C1".into()),
            );
            event.message.as_mut().unwrap().origin.ts = PREVIOUS_TS.into();
            handle_slack_interaction_events(
                SlackInteractionEvent::BlockActions(event),
                client.clone(),
                environment.user_state.clone(),
            )
            .await
            .unwrap();
        }

        // Stop at the update boundary, before the handler can exit the test process.
        let error = handle_slack_interaction_events(
            SlackInteractionEvent::BlockActions(click(SLACK_APPROVAL_APPROVE_ACTION_ID)),
            client,
            environment.user_state,
        )
        .await
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            format!("Failed to update message. channel_id: C1, ts: {TS}")
        );
    }

    #[test]
    fn incomplete_or_unrecognized_clicks_are_ignored_even_without_authorization() {
        let mut state = state();
        state.should_authorize = false;
        let event = click(SLACK_APPROVAL_APPROVE_ACTION_ID);
        for container in [
            SlackInteractionActionContainer::Message(SlackInteractionActionMessageContainer::new(
                TS.into(),
            )),
            SlackInteractionActionContainer::Message(
                SlackInteractionActionMessageContainer::new("".into()).with_channel_id("C1".into()),
            ),
            SlackInteractionActionContainer::View(SlackInteractionActionViewContainer::new(
                "V1".into(),
            )),
        ] {
            let mut invalid = event.clone();
            invalid.container = container;
            assert!(approval_response(&state, invalid).is_none());
        }
        let mut invalid = event.clone();
        invalid.message.as_mut().unwrap().origin.ts = PREVIOUS_TS.into();
        assert!(approval_response(&state, invalid).is_none());
        assert!(approval_response(&state, click("unknown")).is_none());
        let mut missing_user = event.clone();
        missing_user.user = None;
        let mut missing_message = event.clone();
        missing_message.message = None;
        let mut missing_blocks = event.clone();
        missing_blocks.message.as_mut().unwrap().content.blocks = None;
        let mut missing_actions = event;
        missing_actions.actions = None;
        for invalid in [
            missing_user,
            missing_message,
            missing_blocks,
            missing_actions,
        ] {
            assert!(approval_response(&state, invalid).is_none());
        }
    }
}

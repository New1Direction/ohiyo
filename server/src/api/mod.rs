pub mod abuse;
pub mod account;
pub mod auth;
pub mod bans;
pub mod burrow;
pub mod calls;
pub mod channels;
pub mod discord_import;
pub mod dm_links;
pub mod embeds;
pub mod emoji;
pub mod error;
pub mod event_reminders;
pub mod events;
pub mod files;
pub mod gifs;
pub mod ice;
pub mod instances;
pub mod invite_controls;
pub mod invites;
pub mod keys;
pub mod limits;
pub mod livekit;
pub mod messages;
pub mod moderation;
pub mod notifications;
pub mod og;
pub mod overwrites;
pub mod polls;
pub mod profile;
pub mod push;
pub mod reactions;
pub mod read_state;
pub mod reliability;
pub mod roles;
pub mod saved;
pub mod sealed_size;
pub mod search;
pub mod search_query;
pub mod server_pack;
pub mod servers;
pub mod signal;
pub mod threads;
pub mod two_factor;
pub mod users;
pub mod watch;
pub mod webhooks;

use crate::AppState;
use axum::{
    extract::DefaultBodyLimit,
    routing::{delete, get, patch, post, put},
    Router,
};
use emoji::{create_emoji, delete_emoji, list_emojis};

pub fn router() -> Router<AppState> {
    Router::new()
        // Burrow is an explicit, account-scoped surface; it never reads chat.
        .route("/burrow", get(burrow::list))
        .route("/burrow/computer-workspaces", get(burrow::computer::list).post(burrow::computer::create))
        .route("/burrow/tasks/{id}/computer", post(burrow::computer::command))
        .route("/burrow/subscriptions", get(burrow::subscriptions::status))
        .route("/burrow/subscriptions/{provider}", post(burrow::subscriptions::connect).delete(burrow::subscriptions::disconnect))
        .route("/burrow/subscriptions/{provider}/code", post(burrow::subscriptions::complete))
        .route("/burrow/model-routing", get(burrow::routing::get))
        .route("/burrow/model-routing/roles", put(burrow::routing::put_roles))
        .route("/burrow/model-routing/connections", post(burrow::routing::upsert))
        .route("/burrow/model-routing/connections/{id}", delete(burrow::routing::delete))
        .route("/burrow/internal/model-access", post(burrow::routing::access))
        .route("/burrow/tasks", post(burrow::create))
        .route("/burrow/tasks/{id}", delete(burrow::delete_task))
        .route("/burrow/tasks/{id}/run", post(burrow::run))
        .route("/burrow/tasks/{id}/result", patch(burrow::edit))
        .route("/burrow/tasks/{id}/context", get(burrow::context::get))
        .route("/burrow/tasks/{id}/specs", get(burrow::specs::get))
        .route("/burrow/tasks/{id}/presentation", get(burrow::presentation::get).post(burrow::presentation::change))
        .route("/burrow/tasks/{id}/presentation/export", get(burrow::presentation::export))
        .route("/burrow/tasks/{id}/presentation/evaluate", post(burrow::presentation::evaluate))
        .route("/burrow/tasks/{id}/practice", get(burrow::practice::get).post(burrow::practice::generate))
        .route("/burrow/tasks/{id}/practice/review", post(burrow::practice::review))
        .route("/burrow/tasks/{id}/proposals", post(burrow::specs::propose))
        .route("/burrow/tasks/{id}/proposals/{proposal}", post(burrow::specs::decide))
        .route("/burrow/tasks/{id}/research", get(burrow::research::get).post(burrow::research::change))
        .route("/burrow/tasks/{id}/memories", post(burrow::context::remember))
        .route("/burrow/memories/{id}", patch(burrow::context::change_memory))
        .route("/burrow/tasks/{id}/routine", post(burrow::context::save_routine))
        .route("/burrow/tasks/{id}/notes", patch(burrow::context::notes))
        .route("/burrow/tasks/{id}/accept-revision", post(burrow::context::accept))
        .route("/burrow/tasks/{id}/keep-result", post(burrow::context::keep_current))
        .route("/burrow/tasks/{id}/tracker", post(burrow::tracker::change))
        .route("/burrow/tasks/{id}/creation", post(burrow::creation::change))
        .route("/burrow/tasks/{id}/agent", get(burrow::agent::view).post(burrow::agent::start))
        .route("/burrow/tasks/{id}/agent/control", post(burrow::agent::control))
        .route("/burrow/tasks/{id}/agent/evidence/{evidence}", get(burrow::agent::evidence))
        .route("/burrow/tasks/{id}/travel", get(burrow::travel::workflow::view).post(burrow::travel::workflow::save))
        .route("/burrow/tasks/{id}/travel/retry", post(burrow::travel::workflow::retry))
        .route("/burrow/tasks/{id}/travel/reconcile", post(burrow::travel::workflow::reconcile))
        .route("/burrow/internal/travel", post(burrow::travel::workflow::command))
        // Auth
        .route("/auth/register", post(auth::register))
        .route("/auth/login", post(auth::login))
        // The code step of signing in, when two-factor sign-in is on (api::two_factor).
        .route("/auth/login/two-factor", post(two_factor::login_code))
        // Revoke every token minted before now (bumps users.token_version).
        .route("/auth/logout-everywhere", post(auth::logout_everywhere))
        // Change the password; ends every other session and returns a token for this one.
        .route("/auth/password", post(auth::change_password))
        .route("/auth/recover", post(auth::recover_account))
        .route(
            "/users/@me/account-recovery",
            get(auth::account_recovery_status).post(auth::issue_account_recovery),
        )
        // Device linking (QR / one-time code) — add a device without re-entering the password
        .route("/devices/link/start", post(auth::link_start))
        .route("/devices/link/complete", post(auth::link_complete))
        // Users
        // Delete the account (password + typed username). See account.rs.
        .route("/users/@me", get(users::me).delete(account::delete_account))
        .route("/users/@me/saved", get(saved::list_saved))
        .route("/users/search", get(users::search_users))
        .route("/users/@me/friends", get(users::list_friends))
        .route("/users/@me/blocks", get(abuse::list_blocks))
        .route(
            "/users/{user_id}/friendship",
            get(users::get_friendship).delete(users::delete_friendship),
        )
        .route(
            "/users/{user_id}/block",
            post(abuse::block_user).delete(abuse::unblock_user),
        )
        .route(
            "/users/{user_id}/friend-request",
            post(users::send_friend_request),
        )
        .route(
            "/users/{user_id}/friend-request/accept",
            post(users::accept_friend_request),
        )
        .route("/users/@me/dms", get(users::list_dms))
        .route("/users/@me/dms", post(users::open_dm))
        .route("/users/@me/group-dms", post(users::open_group_dm))
        .route(
            "/users/@me/dm-links",
            post(dm_links::create_private_dm_link),
        )
        .route(
            "/dm-links/{token}",
            get(dm_links::preview_private_dm_link)
                .post(dm_links::redeem_private_dm_link)
                .delete(dm_links::revoke_private_dm_link),
        )
        .route(
            "/channels/{channel_id}/recipients",
            get(users::list_recipients).post(users::add_recipient),
        )
        .route(
            "/channels/{channel_id}/recipients/{user_id}",
            delete(users::remove_recipient),
        )
        .route("/users/@me/deadman", get(users::get_deadman))
        .route("/users/@me/deadman", post(users::set_deadman))
        // Profile
        .route("/users/@me/profile", get(profile::get_profile))
        .route("/users/@me/profile", patch(profile::update_profile))
        .route("/users/{user_id}/profile", get(profile::get_user_profile))
        .route("/users/@me/prefs", get(profile::get_prefs))
        .route("/users/@me/prefs", post(profile::set_prefs))
        .route("/users/@me/notification-settings", get(notifications::list))
        // Mark chats read up to their newest message ("Mark as read", "Mark space as read").
        .route("/users/@me/read", post(read_state::mark_read))
        .route(
            "/users/@me/notification-settings/{target_type}/{target_id}",
            put(notifications::set),
        )
        // Two-factor sign-in with an authenticator app (api::two_factor).
        .route("/users/@me/two-factor", get(two_factor::status))
        .route("/users/@me/two-factor/setup", post(two_factor::setup))
        .route("/users/@me/two-factor/enable", post(two_factor::enable))
        .route("/users/@me/two-factor/disable", post(two_factor::disable))
        .route(
            "/users/@me/two-factor/recovery-codes",
            post(two_factor::new_recovery_codes),
        )
        // Encrypted E2E key backup (recovery-code model; server stores ciphertext only)
        .route("/users/@me/key-backup", get(profile::get_key_backup))
        .route("/users/@me/key-backup", put(profile::put_key_backup))
        .route("/users/@me/key-backup", delete(profile::delete_key_backup))
        // Abuse safety: block/report/queue/audit. Reports store metadata, not plaintext.
        .route("/reports", post(abuse::create_report))
        .route("/servers/{server_id}/mod-queue", get(abuse::mod_queue))
        .route(
            "/servers/{server_id}/mod-queue/{report_id}/resolve",
            post(abuse::resolve_report),
        )
        .route(
            "/servers/{server_id}/moderation-actions",
            get(abuse::moderation_actions),
        )
        // Content-free push relay. Payloads intentionally carry no message content.
        .route("/push/config", get(push::config))
        .route(
            "/push/devices",
            get(push::list_devices).put(push::register_device),
        )
        .route("/push/devices/{id}", delete(push::delete_device))
        .route("/push/relay/content-free", post(push::relay_content_free))
        .route("/push/dispatch", post(push::dispatch_content_free))
        // Public reliability/status endpoints. Content-free; no secrets or user content.
        .route("/reliability/status", get(reliability::status_summary))
        .route("/reliability/cost-model", get(reliability::cost_model))
        // Instance-local raw export: SQLite snapshot + uploads + signed manifest.
        .route("/server-pack/export", get(server_pack::export_server_pack))
        // Instant Servers (control plane) — provision a dedicated Ohiyo instance
        .route(
            "/instances",
            get(instances::list_instances).post(instances::create_instance),
        )
        // Whether this server can make Instant Servers at all (the app hides them if not).
        .route("/instances/available", get(instances::instances_available))
        .route(
            "/instances/{id}",
            get(instances::get_instance).delete(instances::delete_instance),
        )
        .route("/instances/{id}/sleep", post(instances::sleep_instance))
        .route("/instances/{id}/wake", post(instances::wake_instance))
        .route("/instances/{id}/tier", patch(instances::set_tier))
        .route("/instances/{id}/export", get(instances::export_instance))
        .route(
            "/instances/{id}/graduate",
            get(instances::graduate_instance),
        )
        // Paid plan (~$8/month per community): Stripe Checkout, cancel, customer portal.
        .route(
            "/instances/{id}/billing/checkout",
            post(instances::billing_checkout),
        )
        .route(
            "/instances/{id}/billing/cancel",
            post(instances::billing_cancel),
        )
        .route("/billing/portal", post(instances::billing_portal))
        // Stripe's signed webhook: no account, the signature is the authentication.
        .route("/billing/stripe/webhook", post(instances::stripe_webhook))
        // Discord import (local/admin Discrawl archive path; env-gated)
        .route(
            "/imports/discord/capability",
            get(discord_import::discrawl_import_capability),
        )
        .route(
            "/imports/discord/connect",
            get(discord_import::discord_connect_info),
        )
        .route(
            "/imports/discord/guilds",
            get(discord_import::list_discord_guilds),
        )
        .route(
            "/imports/discord/managed/run",
            post(discord_import::run_managed_discord_import),
        )
        .route(
            "/imports/discord/managed/jobs",
            post(discord_import::start_managed_discord_import_job),
        )
        .route(
            "/imports/discord/managed/jobs/{job_id}",
            get(discord_import::get_managed_discord_import_job),
        )
        .route(
            "/imports/discord/archive",
            post(discord_import::upload_discrawl_archive)
                .layer(DefaultBodyLimit::max(2 * 1024 * 1024 * 1024)),
        )
        .route(
            "/imports/discord/preview",
            post(discord_import::preview_discrawl_import),
        )
        .route(
            "/imports/discord/run",
            post(discord_import::run_discrawl_import),
        )
        .route(
            "/imports/discord/template",
            post(discord_import::run_discord_template_import),
        )
        .route(
            "/imports/discord/servers/{server_id}/review",
            get(discord_import::get_discord_import_review),
        )
        // Servers
        .route("/servers", get(servers::list_servers))
        .route("/servers", post(servers::create_server))
        .route("/servers/{id}", get(servers::get_server))
        .route("/servers/{id}", delete(servers::delete_server).patch(servers::update_server))
        .route("/servers/{id}/icon", post(servers::set_server_icon))
        // NOTE: there is deliberately no open "/servers/{id}/join" — joining a server
        // requires a valid invite code via POST /invites/{code} (see api::invites).
        // An open join-by-id endpoint let any authed user bypass invites entirely.
        .route("/servers/{id}/leave", post(servers::leave_server))
        .route(
            "/servers/{server_id}/members/{user_id}",
            delete(servers::kick_member),
        )
        .route(
            "/servers/{server_id}/bans/{user_id}",
            post(servers::ban_member),
        )
        .route(
            "/servers/{server_id}/bans/{user_id}",
            delete(servers::unban_member),
        )
        .route("/servers/{server_id}/search", get(search::search_messages))
        // Scheduled events
        .route("/servers/{server_id}/events", get(events::list_events))
        .route("/servers/{server_id}/events", post(events::create_event))
        .route(
            "/servers/{server_id}/events/{event_id}/rsvp",
            post(events::rsvp_event),
        )
        .route(
            "/servers/{server_id}/events/{event_id}/cancel",
            post(events::cancel_event),
        )
        .route(
            "/servers/{server_id}/events/{event_id}",
            delete(events::delete_event).patch(events::edit_event),
        )
        // Roles & permissions
        .route(
            "/servers/{server_id}/me/permissions",
            get(roles::my_permissions),
        )
        .route("/servers/{server_id}/roles", get(roles::list_roles))
        .route("/servers/{server_id}/roles", post(roles::create_role))
        .route(
            "/servers/{server_id}/roles/{role_id}",
            delete(roles::delete_role).patch(roles::update_role),
        )
        .route(
            "/servers/{server_id}/role-order",
            put(roles::reorder_roles),
        )
        .route(
            "/servers/{server_id}/permission-overwrites/{scope_type}/{scope_id}",
            get(overwrites::list_overwrites).delete(overwrites::clear_overwrites),
        )
        .route(
            "/servers/{server_id}/permission-overwrites/{scope_type}/{scope_id}/{target_type}/{target_id}",
            put(overwrites::set_overwrite).delete(overwrites::delete_overwrite),
        )
        .route(
            "/servers/{server_id}/members/{user_id}/roles",
            get(roles::member_role_ids),
        )
        .route(
            "/servers/{server_id}/members/{user_id}/roles/{role_id}",
            put(roles::assign_role),
        )
        .route(
            "/servers/{server_id}/members/{user_id}/roles/{role_id}",
            delete(roles::unassign_role),
        )
        // Invites
        .route(
            "/servers/{id}/invites",
            get(invite_controls::list_invites).post(invites::create_invite),
        )
        .route(
            "/servers/{server_id}/invite-settings",
            get(invite_controls::get_invite_settings)
                .patch(invite_controls::update_invite_settings),
        )
        .route("/servers/{server_id}/bans", get(bans::list_bans))
        .route(
            "/servers/{server_id}/timeouts",
            get(moderation::list_timeouts),
        )
        .route(
            "/servers/{server_id}/moderatable",
            get(moderation::list_moderatable),
        )
        .route(
            "/servers/{server_id}/members/{user_id}/timeout",
            put(moderation::set_timeout).delete(moderation::remove_timeout),
        )
        .route(
            "/channels/{channel_id}/slowmode",
            put(moderation::set_slowmode),
        )
        .route("/invites/{code}", get(invites::get_invite))
        .route("/invites/{code}", post(invites::redeem_invite))
        .route("/invites/{code}", delete(invites::revoke_invite))
        // Channels
        .route(
            "/servers/{server_id}/channels",
            get(channels::list_channels),
        )
        .route(
            "/servers/{server_id}/channels",
            post(channels::create_channel),
        )
        .route(
            "/servers/{server_id}/categories",
            post(channels::create_category),
        )
        .route(
            "/servers/{server_id}/categories/{category_id}",
            delete(channels::delete_category),
        )
        .route(
            "/servers/{server_id}/channels/{channel_id}/category",
            put(channels::set_channel_category),
        )
        .route("/channels/{id}", delete(channels::delete_channel).patch(channels::update_channel))
        // Incoming webhooks: made per text channel by people who manage channels; posted to
        // with no account at their secret URL (see api::webhooks).
        .route(
            "/channels/{channel_id}/webhooks",
            get(webhooks::list_webhooks).post(webhooks::create_webhook),
        )
        .route(
            "/webhooks/{id}",
            patch(webhooks::update_webhook).delete(webhooks::delete_webhook),
        )
        .route("/webhooks/{id}/token", post(webhooks::renew_token))
        .route(
            "/webhooks/{id}/{token}",
            post(webhooks::post_message).layer(DefaultBodyLimit::max(webhooks::MAX_BODY_BYTES)),
        )
        // Calls in DMs and group chats: ring the others, or decline a ring (see api::calls).
        .route("/channels/{channel_id}/call", post(calls::start_call))
        .route(
            "/channels/{channel_id}/call/decline",
            post(calls::decline_call),
        )
        // Threads: started from a message in a space's text channel, listed per channel.
        .route(
            "/channels/{channel_id}/threads",
            get(threads::list_threads).post(threads::create_thread),
        )
        .route(
            "/threads/{id}",
            patch(threads::rename_thread).delete(threads::delete_thread),
        )
        .route(
            "/threads/{id}/follow",
            put(threads::follow_thread).delete(threads::unfollow_thread),
        )
        // Messages
        .route(
            "/channels/{channel_id}/messages",
            get(messages::list_messages),
        )
        .route(
            "/channels/{channel_id}/messages",
            post(messages::send_message),
        )
        .route("/channels/{channel_id}/reads", get(messages::list_reads))
        .route(
            "/channels/{channel_id}/hidden-messages",
            get(abuse::list_hidden_messages),
        )
        .route(
            "/channels/{channel_id}/disappearing",
            patch(messages::set_disappearing),
        )
        .route(
            "/channels/{channel_id}/sender-key",
            post(messages::distribute_sender_key),
        )
        .route(
            "/channels/{channel_id}/voice-key",
            post(messages::distribute_voice_key),
        )
        .route("/channels/{channel_id}/watch", get(watch::get_watch))
        .route(
            "/channels/{channel_id}/messages/{id}",
            patch(messages::edit_message),
        )
        .route(
            "/channels/{channel_id}/messages/{id}",
            delete(messages::delete_message),
        )
        .route(
            "/channels/{channel_id}/messages/{id}/hide",
            post(abuse::hide_message),
        )
        .route("/channels/{channel_id}/polls", post(polls::create_poll))
        .route(
            "/channels/{channel_id}/polls/{message_id}/vote",
            post(polls::vote_poll),
        )
        .route("/channels/{channel_id}/pins", get(messages::list_pins))
        .route(
            "/channels/{channel_id}/messages/{id}/pin",
            post(messages::pin_message),
        )
        .route(
            "/channels/{channel_id}/messages/{id}/pin",
            delete(messages::unpin_message),
        )
        .route(
            "/channels/{channel_id}/messages/{message_id}/save",
            post(saved::save_message),
        )
        .route(
            "/channels/{channel_id}/messages/{message_id}/save",
            delete(saved::unsave_message),
        )
        // Reactions — toggle with POST (idempotent add/remove)
        .route(
            "/channels/{channel_id}/messages/{message_id}/react/{emoji}",
            post(reactions::toggle_reaction),
        )
        // Files — large streaming uploads, capped at 2 GiB to bound disk-exhaustion DoS
        .route(
            "/upload",
            post(files::upload_file).layer(DefaultBodyLimit::max(2 * 1024 * 1024 * 1024)),
        )
        // Custom server emoji (Nitro-parity)
        .route("/servers/{server_id}/emojis", get(list_emojis))
        .route("/servers/{server_id}/emojis", post(create_emoji))
        .route(
            "/servers/{server_id}/emojis/{emoji_id}",
            delete(delete_emoji),
        )
        // Avatar upload
        .route("/users/@me/avatar", post(profile::set_avatar))
        .route("/users/@me/banner", post(profile::set_banner))
        // E2E encryption public-key directory (legacy static-key scheme)
        .route("/users/@me/key", post(keys::publish_key))
        .route("/users/{user_id}/key", get(keys::get_key))
        // Signal Protocol (X3DH) prekey directory — forward-secret sessions
        .route("/signal/keys", post(signal::publish_keys))
        .route("/signal/keys/count", get(signal::prekey_count))
        .route("/users/{user_id}/prekey-bundles", get(signal::get_bundles))
        .route(
            "/users/{user_id}/identity-keys",
            get(signal::get_identity_keys),
        )
        .route("/users/@me/devices", get(signal::list_devices))
        .route(
            "/users/@me/devices/{device_id}",
            delete(signal::remove_device),
        )
        // WebRTC ICE config: STUN + time-limited TURN credentials
        .route("/ice-servers", get(ice::ice_servers))
        // GIF search, through KLIPY with the server's key (api::gifs)
        .route("/gifs/search", get(gifs::search))
        .route("/gifs/trending", get(gifs::trending))
        // LiveKit SFU: feature-flagged config + room-scoped join tokens
        .route("/livekit/config", get(livekit::livekit_config))
        .route(
            "/channels/{channel_id}/livekit-token",
            post(livekit::create_livekit_token),
        )
        // Open Graph / link preview proxy (authenticated + SSRF-guarded)
        .route("/og", get(og::fetch_og))
        // One-time ticket to open the gateway WebSocket (keeps the JWT out of the URL)
        .route("/ws/ticket", post(crate::gateway::create_ws_ticket))
}

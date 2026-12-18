//! Every test, in one binary.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::cast_possible_truncation,
    clippy::needless_pass_by_value,
    reason = "a fixture that does not hold is a failing test either way, and test frames are small"
)]

mod app;
mod copies;
mod fake;
mod flows;
mod icons;
mod live;
mod net_conn;
mod net_fetch;
mod net_http;
mod net_sock;
mod net_tls;
mod net_ws;
mod pages;
mod pages_account;
mod pages_automation;
mod pages_chat;
mod pages_commands;
mod pages_context;
mod pages_document;
mod pages_files;
mod pages_files_save;
mod pages_files_transfer;
mod pages_home;
mod pages_job_form;
mod pages_jobs;
mod pages_notifications;
mod pages_reader;
mod pages_sessions;
mod pages_settings;
mod pages_setup;
mod pages_tasks;
mod pages_trusted;
mod pages_workspaces;
mod render_kind;
mod render_markdown;
mod render_wrap;
mod schema;
mod store;
mod tls_front;
mod widgets_editor;

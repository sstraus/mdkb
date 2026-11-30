//! Integration tests for `mdkb` MCP tool handlers.

#[path = "mcp/usage_tool_test.rs"]
mod usage_tool_test;

#[path = "mcp/memory_search_payload_test.rs"]
mod memory_search_payload_test;

#[path = "mcp/live_client.rs"]
mod live_client;

#[path = "mcp/launch_scope_test.rs"]
mod launch_scope_test;

#[path = "mcp/get_resolution_test.rs"]
mod get_resolution_test;

#[path = "mcp/error_codes_test.rs"]
mod error_codes_test;

#[path = "mcp/single_root_hint_test.rs"]
mod single_root_hint_test;

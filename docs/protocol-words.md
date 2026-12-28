# Reserved protocol words

ader refuses a provider key that matches all or part of one of these words.
Matching is case-sensitive. Masking that key would also change
the messages that ader exchanges with the model. A longer key may contain a
whole word from this list.

Every key must also be at least 16 bytes after trimming. See
[credentials and redaction](security.md#credentials-and-redaction).

- `ProviderDisabled`
- `accepted_prediction_tokens`
- `additionalProperties`
- `ambiguous_import`
- `ambiguous_symbol`
- `anthropic-claude-v1`
- `authentication_error`
- `azure-openai-responses-v1`
- `branch.autoSetupMerge`
- `budget.declaration_tokens`
- `budget.max_file_kb`
- `cache_creation_input_tokens`
- `cache_read_input_tokens`
- `cache_write_tokens`
- `chat.completion.chunk`
- `compaction_delta`
- `completion_tokens`
- `completion_tokens_details`
- `config_chain_too_large`
- `content_block_delta`
- `content_block_start`
- `content_block_stop`
- `core.attributesFile`
- `core.attributesfile`
- `core.excludesFile`
- `core.excludesfile`
- `core.logAllRefUpdates`
- `cost_unknown_calls`
- `coverage_incomplete`
- `declaration_tokens`
- `declarations.d.ts`
- `dependentSchemas`
- `discarded_changes`
- `eager_input_streaming`
- `encrypted_content`
- `enforced_spend_limit_reached`
- `ephemeral_1h_input_tokens`
- `ephemeral_5m_input_tokens`
- `events_truncated`
- `exclusiveMaximum`
- `exclusiveMinimum`
- `google-gemini-v1`
- `hooks.truncate_kb`
- `host_calls_dropped`
- `importer_unparsed`
- `input_json_delta`
- `insufficient_quota`
- `invalid_request_error`
- `log.showSignature`
- `maintenance.auto`
- `max_completion_tokens`
- `max_output_tokens`
- `model.max_tokens`
- `model_context_window_exceeded`
- `namespace_import`
- `openai-responses-v1`
- `output_tokens_details`
- `overloaded_error`
- `parser_unavailable`
- `patternProperties`
- `permission_error`
- `prompt_cache_hit_tokens`
- `prompt_cache_miss_tokens`
- `prompt_tokens_details`
- `rate_limit_error`
- `rate_limit_exceeded`
- `reasoning.encrypted`
- `reasoning.summary`
- `reasoning_content`
- `reasoning_details`
- `reasoning_effort`
- `reasoning_tokens`
- `redacted_thinking`
- `rejected_prediction_tokens`
- `sandbox.bwrap_path`
- `source_unreadable`
- `structuredContent`
- `supportedVersions`
- `truncated_fields`
- `unparsed_exports`
- `unreadable_directories`
- `unreadable_files`
- `unresolved_import`
- `upstream_inference_completions_cost`
- `upstream_inference_cost`
- `upstream_inference_prompt_cost`
- `user.useConfigOnly`
- `xai-responses-v1`

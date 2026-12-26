-- Rows for the scratch home, so each page has something to show and to act on.
-- Applied once, after the daemon has created its schema. The ids are part of
-- the spec's route list (spec/actions.ts).
PRAGMA busy_timeout = 5000;
BEGIN;

CREATE TEMP TABLE t AS SELECT CAST(strftime('%s', 'now') AS INTEGER) AS now;

INSERT OR IGNORE INTO sessions (id, created_at, updated_at, total_tokens, model, title, pinned)
SELECT 'pbt-long', now - 90000, now - 600, 48000, 'pbt-stub',
       'A conversation with a title that is much longer than the sidebar can show on one line', 1 FROM t
UNION ALL SELECT 'pbt-tools', now - 200000, now - 90000, 9000, 'pbt-stub', 'Tool calls', 0 FROM t
UNION ALL SELECT 'pbt-empty', now - 400000, now - 300000, 0, 'pbt-stub', '', 0 FROM t
UNION ALL SELECT 'subscription:sub_pbt', now - 7200, now - 3600, 700, 'pbt-stub', 'Failed payments', 0 FROM t;

WITH RECURSIVE n(i) AS (SELECT 0 UNION ALL SELECT i + 1 FROM n WHERE i < 119)
INSERT INTO messages (session_id, role, content, created_at)
SELECT 'pbt-long', CASE i % 2 WHEN 0 THEN 'user' ELSE 'assistant' END,
       CASE i % 2
         WHEN 0 THEN 'Question ' || i || ': what does the build do, and why is it slow?'
         ELSE '**Answer ' || i || '.** It compiles the crates, then links them.' || char(10) || char(10)
              || '| Step | Time |' || char(10) || '| --- | --- |' || char(10) || '| Link | 90 s |' || char(10) || char(10)
              || '```sh' || char(10) || 'cargo build --release --locked --target aarch64-apple-darwin --bin borgd --bin borg' || char(10) || '```'
       END, now - 90000 + i * 60 FROM n, t;

INSERT INTO messages (session_id, role, content, tool_calls_json, tool_call_id, created_at)
SELECT 'pbt-tools', 'user', 'List the files and fix the typo.', NULL, NULL, now - 199000 FROM t
UNION ALL SELECT 'pbt-tools', 'assistant', 'I look at the folder first.',
  '[{"id":"call_a","type":"function","function":{"name":"run_shell","arguments":"{\"command\":\"ls -la\"}"}},{"id":"call_b","type":"function","function":{"name":"read_file","arguments":"{\"path\":\"notes.md\"}"}}]',
  NULL, now - 198990 FROM t
UNION ALL SELECT 'pbt-tools', 'tool', 'total 8' || char(10) || '-rw-r--r-- 1 me staff 120 notes.md', NULL, 'call_a', now - 198980 FROM t
UNION ALL SELECT 'pbt-tools', 'tool', 'Error: file not found', NULL, 'call_b', now - 198970 FROM t
UNION ALL SELECT 'pbt-tools', 'assistant', 'There is one file, and I could not read it.', NULL, NULL, now - 198960 FROM t
UNION ALL SELECT 'subscription:sub_pbt', 'user', 'A payment failed: ch_123, 42.00 USD.', NULL, NULL, now - 3700 FROM t
UNION ALL SELECT 'subscription:sub_pbt', 'assistant', 'The card expired. No action is needed from you.', NULL, NULL, now - 3600 FROM t;

INSERT OR IGNORE INTO scheduled_tasks
  (id, name, prompt, schedule_type, schedule_expr, timezone, status, next_run, created_at, last_error)
SELECT 'pbt-task-cron', 'Morning summary', 'Summarize what changed since yesterday.', 'cron', '0 0 9 * * 1-5', 'local', 'active', now + 40000, now - 900000, NULL FROM t
UNION ALL SELECT 'pbt-task-paused', 'A paused task with a name long enough to need the whole row and then some more', 'Check the queue.', 'interval', '30m', 'local', 'paused', NULL, now - 800000, 'The model endpoint refused the request.' FROM t
UNION ALL SELECT 'pbt-task-once', 'Send the reminder', 'Remind me about the review.', 'once', '2027-01-05T09:00:00Z', 'local', 'active', now + 864000, now - 1000, NULL FROM t;

INSERT INTO task_runs (task_id, started_at, duration_ms, result, error, status)
SELECT 'pbt-task-cron', now - 86400, 4200, 'Three commits landed.', NULL, 'success' FROM t
UNION ALL SELECT 'pbt-task-cron', now - 172800, 900, NULL, 'The network was down.', 'failed' FROM t
UNION ALL SELECT 'pbt-task-cron', now - 259200, 0, NULL, NULL, 'missed' FROM t
UNION ALL SELECT 'pbt-task-paused', now - 500000, 100, NULL, 'The model endpoint refused the request.', 'failed' FROM t;

INSERT OR IGNORE INTO subscriptions
  (id, name, source, provider, auth_scheme, filter, instruction, status, rate_limit_per_hour,
   timeout_secs, dropped_count, created_at, updated_at, last_event_at, last_run_status, last_error)
SELECT 'sub_pbt', 'Failed payments', 'webhook', 'stripe', 'stripe', '{"kinds":["charge.failed"]}',
       'Say why the payment failed.', 'active', 30, 600, 0, now - 90000, now - 3600, now - 3600, 'succeeded', NULL FROM t
UNION ALL SELECT 'sub_pbt_storm', 'Every push to every repository in the organization, all branches', 'webhook', 'github', 'github', '{}',
       'Review the push.', 'storm', 5, 600, 412, now - 90000, now - 60, now - 60, 'failed', 'The model endpoint refused the request.' FROM t
UNION ALL SELECT 'sub_pbt_internal', 'Finished goals', 'internal', 'borg', 'none', '{"kinds":["goal.completed"]}',
       'Tell me the result.', 'paused', 30, 600, 0, now - 90000, now - 90000, NULL, NULL, NULL FROM t;

INSERT OR IGNORE INTO subscription_events
  (id, subscription_id, kind, summary, payload, status, run_id, received_at, started_at, finished_at, duration_ms, result, error)
SELECT 'evt_pbt_1', 'sub_pbt', 'charge.failed', 'A payment of 42.00 USD failed', '{"id":"ch_123","amount":4200}', 'succeeded', 'run_1', now - 3600, now - 3599, now - 3590, 9000, 'The card expired.', NULL FROM t
UNION ALL SELECT 'evt_pbt_2', 'sub_pbt', 'charge.failed', 'A payment failed, with a summary that carries_one_very_long_identifier_that_does_not_break_anywhere_at_all_0123456789', '{"id":"ch_124"}', 'failed', 'run_2', now - 7200, now - 7199, now - 7100, 99000, NULL, 'The model endpoint refused the request.' FROM t
UNION ALL SELECT 'evt_pbt_3', 'sub_pbt', 'charge.succeeded', 'A payment went through', '{}', 'skipped', NULL, now - 7300, NULL, now - 7300, NULL, NULL, 'The filter left it out.' FROM t
UNION ALL SELECT 'evt_pbt_4', 'sub_pbt', 'charge.failed', 'A repeated failure', '{}', 'silent', 'run_3', now - 7400, now - 7399, now - 7395, 4000, NULL, NULL FROM t;

INSERT OR IGNORE INTO meetings
  (id, title, state, source_app, attendees_json, started_at, ended_at, dir, notes, summary_md, unread, error, created_at, updated_at)
SELECT 'mtg_pbt', 'Release planning', 'done', 'zoom.us', '[{"name":"Ada","email":"ada@example.com"},{"name":"","email":"grace@example.com"}]',
       now - 100000, now - 97000, '/nonexistent/pbt', 'Ship on Friday.', '## Decisions' || char(10) || '- Ship on Friday' || char(10) || '- Keep the artifacts small', 1, NULL, now - 100000, now - 97000 FROM t
UNION ALL SELECT 'mtg_pbt_failed', '', 'failed', '', '[]', now - 200000, now - 199000, '/nonexistent/pbt2', '', NULL, 0, 'The summary failed.', now - 200000, now - 199000 FROM t;

INSERT OR IGNORE INTO meeting_segments (meeting_id, track, seq, start_ms, end_ms, text)
VALUES ('mtg_pbt', 'mic', 0, 0, 4000, 'When do we ship?'),
       ('mtg_pbt', 'system', 0, 4100, 9000, 'Friday, if the checks are green.'),
       ('mtg_pbt', 'mic', 1, 9100, 12000, 'Good.');

INSERT OR IGNORE INTO calendar_events
  (id, source, title, start_unix, end_unix, all_day, attendees_json, join_url, provider, synced_at)
SELECT 'ics:pbt', 'ics', 'Weekly review', now + 86400, now + 90000, 0, '[{"name":"Ada","email":"ada@example.com"}]', 'https://meet.example.com/abc', 'meet', now FROM t
UNION ALL SELECT 'ics:pbt-day', 'ics', 'Company holiday', now + 172800, now + 259200, 1, '[]', '', '', now FROM t;

WITH RECURSIVE n(i) AS (SELECT 0 UNION ALL SELECT i + 1 FROM n WHERE i < 59)
INSERT INTO token_usage (timestamp, prompt_tokens, completion_tokens, total_tokens, provider, model, cost_usd, session_id, duration_ms)
SELECT now - i * 40000, 1000 + i * 37, 100 + i, 1100 + i * 38, 'openrouter',
       CASE i % 3 WHEN 0 THEN 'anthropic/claude-sonnet' WHEN 1 THEN 'openai/gpt' ELSE 'a-model-with-no-known-price' END,
       CASE i % 3 WHEN 2 THEN NULL ELSE 0.01 * (i + 1) END, 'pbt-long', 1500 FROM n, t;

COMMIT;

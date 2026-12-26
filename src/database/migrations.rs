//! Append only. Never edit a migration that has been released - add a new one.
//! Versions, names and SQL are the TS ones, so a database the TS backend migrated is recognised.
pub struct Migration { pub version: i32, pub name: &'static str, pub sql: &'static str }

pub const MIGRATIONS: &[Migration] = &[
    Migration {
        version: 1,
        name: "users and money systems",
        sql: r#"
            CREATE TABLE users (
                id TEXT PRIMARY KEY,                       -- Twitch user id
                login TEXT NOT NULL DEFAULT '',
                display_name TEXT NOT NULL DEFAULT '',
                notes TEXT NOT NULL DEFAULT '',
                assets_enabled BOOLEAN NOT NULL DEFAULT TRUE,
                asset_mode TEXT NOT NULL DEFAULT 'random' CHECK (asset_mode IN ('random', 'all')),
                message_count BIGINT NOT NULL DEFAULT 0,
                last_greeted_stream_id TEXT,
                first_seen_at TIMESTAMPTZ NOT NULL DEFAULT now(),
                last_seen_at TIMESTAMPTZ NOT NULL DEFAULT now(),
                created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
                updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
            );

            CREATE INDEX users_login_idx ON users (lower(login));
            CREATE INDEX users_last_seen_idx ON users (last_seen_at DESC);

            -- Assets (alert configs) played on the user's first message per stream.
            CREATE TABLE user_assets (
                id SERIAL PRIMARY KEY,
                user_id TEXT NOT NULL REFERENCES users (id) ON DELETE CASCADE,
                asset TEXT NOT NULL,
                enabled BOOLEAN NOT NULL DEFAULT TRUE,
                position INTEGER NOT NULL DEFAULT 0,
                UNIQUE (user_id, asset)
            );

            CREATE TABLE currencies (
                id SERIAL PRIMARY KEY,
                key TEXT NOT NULL UNIQUE CHECK (key ~ '^[a-z0-9_]{1,32}$'),
                name TEXT NOT NULL,
                -- Chat command without "!", NULL = no command.
                command TEXT UNIQUE CHECK (command IS NULL OR command ~ '^[a-z0-9_]{1,32}$'),
                enabled BOOLEAN NOT NULL DEFAULT TRUE,
                starting_balance BIGINT NOT NULL DEFAULT 0 CHECK (starting_balance >= 0),
                per_message BIGINT NOT NULL DEFAULT 0 CHECK (per_message >= 0),
                message_cooldown_seconds INTEGER NOT NULL DEFAULT 60 CHECK (message_cooldown_seconds >= 0),
                message_rewards_offline BOOLEAN NOT NULL DEFAULT FALSE,
                per_watch_interval BIGINT NOT NULL DEFAULT 0 CHECK (per_watch_interval >= 0),
                watch_interval_minutes INTEGER NOT NULL DEFAULT 10 CHECK (watch_interval_minutes >= 1),
                -- follow, sub, gift_sub, bits_per_100, raid, raid_per_viewer
                rewards JSONB NOT NULL DEFAULT '{}'::jsonb,
                allow_transfer BOOLEAN NOT NULL DEFAULT TRUE,
                created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
                updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
            );

            CREATE TABLE balances (
                user_id TEXT NOT NULL REFERENCES users (id) ON DELETE CASCADE,
                currency_id INTEGER NOT NULL REFERENCES currencies (id) ON DELETE CASCADE,
                balance BIGINT NOT NULL DEFAULT 0 CHECK (balance >= 0),
                last_message_reward_at TIMESTAMPTZ,
                PRIMARY KEY (user_id, currency_id)
            );

            CREATE INDEX balances_top_idx ON balances (currency_id, balance DESC);

            -- Audit log. High-frequency rewards (messages, watch time) are not logged.
            CREATE TABLE currency_transactions (
                id BIGSERIAL PRIMARY KEY,
                user_id TEXT NOT NULL REFERENCES users (id) ON DELETE CASCADE,
                currency_id INTEGER NOT NULL REFERENCES currencies (id) ON DELETE CASCADE,
                delta BIGINT NOT NULL,
                balance_after BIGINT NOT NULL,
                reason TEXT NOT NULL DEFAULT '',
                created_at TIMESTAMPTZ NOT NULL DEFAULT now()
            );

            CREATE INDEX currency_transactions_user_idx ON currency_transactions (user_id, created_at DESC);
        "#,
    },
    Migration {
        version: 2,
        name: "first message assets off by default, no random mode",
        sql: r#"
            ALTER TABLE users DROP COLUMN asset_mode;
            ALTER TABLE users ALTER COLUMN assets_enabled SET DEFAULT FALSE;

            -- Nobody chose this for users without assets; users that already
            -- have assets were set up on purpose and keep playing them.
            UPDATE users SET assets_enabled = FALSE
            WHERE NOT EXISTS (SELECT 1 FROM user_assets a WHERE a.user_id = users.id);
        "#,
    },
    Migration {
        version: 3,
        name: "interaction log and reverting money changes",
        sql: r#"
            CREATE TABLE interaction_log (
                id BIGSERIAL PRIMARY KEY,
                uuid TEXT NOT NULL UNIQUE,
                name TEXT NOT NULL,
                source TEXT NOT NULL,
                state TEXT NOT NULL,
                user_id TEXT,                              -- no reference: not every viewer is in users
                user_name TEXT NOT NULL DEFAULT '',
                error TEXT,
                created_at TIMESTAMPTZ NOT NULL,
                finished_at TIMESTAMPTZ
            );

            CREATE INDEX interaction_log_created_idx ON interaction_log (created_at DESC);

            ALTER TABLE currency_transactions
                ADD COLUMN interaction_uuid TEXT,          -- no reference: the price is paid before the interaction is stored
                ADD COLUMN transfer_id TEXT,               -- the same for both sides
                -- UNIQUE: a change is taken back once. Deferred, so a backup restores in any order.
                ADD COLUMN reverts BIGINT UNIQUE REFERENCES currency_transactions (id) ON DELETE CASCADE DEFERRABLE INITIALLY DEFERRED;

            -- Both sides of a transfer were written in one transaction, so now() was the same.
            WITH pairs AS (
                SELECT s.id AS sent, r.id AS received
                FROM currency_transactions s
                JOIN currency_transactions r ON r.created_at = s.created_at AND r.currency_id = s.currency_id AND r.delta = -s.delta AND r.user_id <> s.user_id
                WHERE s.delta < 0 AND s.reason LIKE 'transfer to %' AND r.reason LIKE 'transfer from %'
            )
            UPDATE currency_transactions t SET transfer_id = 'transfer_' || pairs.sent
            FROM pairs WHERE t.id IN (pairs.sent, pairs.received);
        "#,
    },
    Migration {
        version: 4,
        name: "variable changes in the interaction log",
        sql: r#"
            CREATE TABLE variable_changes (
                id BIGSERIAL PRIMARY KEY,
                key TEXT NOT NULL,
                old_value JSONB,                           -- NULL = did not exist
                new_value JSONB,                           -- NULL = deleted
                reason TEXT NOT NULL DEFAULT '',
                interaction_uuid TEXT,
                created_at TIMESTAMPTZ NOT NULL
            );

            CREATE INDEX variable_changes_created_idx ON variable_changes (created_at DESC);
        "#,
    },
    Migration {
        version: 5,
        name: "interaction log in the cache backend",
        sql: "DROP TABLE interaction_log, variable_changes;",
    },
    Migration {
        version: 6,
        name: "interaction log with its variable changes in one table",
        sql: r#"
            CREATE TABLE interaction_log (
                uuid TEXT PRIMARY KEY,                     -- of the interaction, or of what else changed the variables
                name TEXT NOT NULL,
                source TEXT,                               -- NULL = only variable changes, no interaction
                state TEXT NOT NULL,
                user_id TEXT,                              -- no reference: not every viewer is in users
                user_name TEXT NOT NULL DEFAULT '',
                error TEXT,
                created_at TIMESTAMPTZ NOT NULL,
                finished_at TIMESTAMPTZ,
                variables JSONB NOT NULL DEFAULT '[]'      -- [{key, old_value, new_value, ...}], oldest first
            );

            CREATE INDEX interaction_log_created_idx ON interaction_log (created_at DESC);
        "#,
    },
];

pub fn latest_version() -> i32 { MIGRATIONS.iter().map(|migration| migration.version).max().unwrap_or(0) }

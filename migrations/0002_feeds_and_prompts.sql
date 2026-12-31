-- One thing that should keep delivering: a connector, or a single entity within one. When it goes quiet for longer
-- than quiet_hours, one alert is sent; alerted_at is cleared when data flows again.
CREATE TABLE feed (
    key          text PRIMARY KEY,
    name         text NOT NULL,
    last_data    timestamptz,
    quiet_hours  real NOT NULL,
    alerted_at   timestamptz
);

-- Prompts already sent, so a restart does not repeat one.
CREATE TABLE prompt_sent (
    key  text PRIMARY KEY,
    at   timestamptz NOT NULL DEFAULT now()
);

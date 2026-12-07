DROP INDEX idx_bans_list_actor;
CREATE INDEX idx_bans_list_actor ON bans(guild_id, moderator_id, moderator_name DESC);

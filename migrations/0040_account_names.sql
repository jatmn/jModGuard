-- Names from dashboard sign-ins, so the access lists still show them after an
-- API restart. Display data only: these rows never authorize access.
CREATE TABLE account_names (
    user_id INTEGER PRIMARY KEY CHECK (user_id > 0),
    username TEXT NOT NULL CHECK (length(username) BETWEEN 1 AND 64),
    display_name TEXT CHECK (display_name IS NULL OR length(display_name) BETWEEN 1 AND 64)
);

-- Everyone the System admins, Server admins and Server approvals pages list.
CREATE VIEW access_accounts AS
    SELECT user_id FROM system_admins
    UNION ALL SELECT user_id FROM server_admins
    UNION ALL SELECT user_id FROM server_admin_requests WHERE denied=0;

-- A name goes with the last row that lists its person, whichever writer ends
-- it. An approval inserts the grant before it deletes the request, so the name
-- stays.
CREATE TRIGGER account_name_system_admin_deleted AFTER DELETE ON system_admins
WHEN NOT EXISTS (SELECT 1 FROM access_accounts WHERE user_id=OLD.user_id)
BEGIN DELETE FROM account_names WHERE user_id=OLD.user_id; END;

CREATE TRIGGER account_name_server_admin_deleted AFTER DELETE ON server_admins
WHEN NOT EXISTS (SELECT 1 FROM access_accounts WHERE user_id=OLD.user_id)
BEGIN DELETE FROM account_names WHERE user_id=OLD.user_id; END;

CREATE TRIGGER account_name_request_deleted AFTER DELETE ON server_admin_requests
WHEN NOT EXISTS (SELECT 1 FROM access_accounts WHERE user_id=OLD.user_id)
BEGIN DELETE FROM account_names WHERE user_id=OLD.user_id; END;

CREATE TRIGGER account_name_request_denied AFTER UPDATE OF denied ON server_admin_requests
WHEN NOT EXISTS (SELECT 1 FROM access_accounts WHERE user_id=OLD.user_id)
BEGIN DELETE FROM account_names WHERE user_id=OLD.user_id; END;

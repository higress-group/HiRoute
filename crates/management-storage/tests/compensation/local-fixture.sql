CREATE TABLE fixture_target (workspace text, control_epoch text, session_id text);
CREATE TABLE fixture_content (body text);
CREATE TABLE fixture_tombstone (workspace text, control_epoch text, session_id text);
CREATE TABLE fixture_effects (calls integer);
CREATE TABLE fixture_deleted (body text, top_xid text);
CREATE TABLE fixture_new_epoch_content (body text);
CREATE TABLE fixture_new_epoch_tombstone (body text);

INSERT INTO fixture_content VALUES ('synthetic body');
INSERT INTO fixture_effects VALUES (0);
INSERT INTO fixture_new_epoch_content VALUES ('new epoch sentinel');

CREATE FUNCTION fixture_capture_delete() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO fixture_deleted VALUES (OLD.body, pg_current_xact_id()::text);
    RETURN OLD;
END;
$$;
CREATE TRIGGER fixture_capture_delete AFTER DELETE ON fixture_content
    FOR EACH ROW EXECUTE FUNCTION fixture_capture_delete();

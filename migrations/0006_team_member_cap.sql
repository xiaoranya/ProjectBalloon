-- P3-027: the team roster is capped at 20 members. A row-level CHECK cannot
-- count sibling rows, so the cap is an AFTER INSERT trigger; the error names
-- a constraint so the API maps it to a 409 instead of a 500.
CREATE FUNCTION project_balloon_enforce_team_member_cap() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    IF (SELECT count(*) FROM team_members WHERE team_id = NEW.team_id) > 20 THEN
        RAISE EXCEPTION 'team member cap exceeded'
            USING CONSTRAINT = 'team_members_cap', ERRCODE = 'integrity_constraint_violation';
    END IF;
    RETURN NEW;
END;
$$;

DROP TRIGGER IF EXISTS trg_team_members_cap ON team_members;
CREATE TRIGGER trg_team_members_cap
    AFTER INSERT ON team_members
    FOR EACH ROW EXECUTE FUNCTION project_balloon_enforce_team_member_cap();

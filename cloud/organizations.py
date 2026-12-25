"""Organization directory. Team roles are never inherited from the directory."""
import secrets
import time


def initialize(db):
    db.executescript("""
        CREATE TABLE IF NOT EXISTS organizations(id TEXT PRIMARY KEY, name TEXT NOT NULL);
        CREATE TABLE IF NOT EXISTS directory(org TEXT, principal TEXT, role TEXT,
            PRIMARY KEY(org, principal));
        CREATE TABLE IF NOT EXISTS team_org(team TEXT PRIMARY KEY, org TEXT NOT NULL);
        CREATE TABLE IF NOT EXISTS directory_events(org TEXT, at REAL, actor TEXT,
            action TEXT, subject TEXT);
    """)
    # Each unassigned legacy team gets a separate organization. No file moves.
    with db:
        db.execute("BEGIN IMMEDIATE")
        for team, name in db.execute(
            "SELECT id,name FROM teams WHERE NOT EXISTS (SELECT 1 FROM team_org WHERE team=id)"
        ).fetchall():
            org = secrets.token_hex(16)
            db.execute("INSERT INTO organizations VALUES(?,?)", (org, name))
            db.execute("INSERT INTO team_org VALUES(?,?)", (team, org))
            db.execute("""
                INSERT INTO directory
                SELECT ?,principal,CASE WHEN role='owner' THEN 'owner' ELSE 'member' END
                FROM members WHERE team=?
            """, (org, team))


def create_org(db, name, actor):
    org = secrets.token_hex(16)
    db.execute("INSERT INTO organizations VALUES(?,?)", (org, name))
    db.execute("INSERT INTO directory VALUES(?,?,'owner')", (org, actor))
    return org


def owns(db, org, actor):
    return bool(db.execute(
        "SELECT 1 FROM directory WHERE org=? AND principal=? AND role='owner'", (org, actor)
    ).fetchone())


def change_member(db, org, actor, principal, action):
    if not owns(db, org, actor) or actor == principal or action not in ("add", "remove"):
        raise ValueError("Invalid membership change")
    if action == "add":
        db.execute("INSERT OR IGNORE INTO directory VALUES(?,?,'member')", (org, principal))
    else:
        if db.execute("""
            SELECT 1 FROM members JOIN team_org USING(team)
            WHERE org=? AND principal=? AND role='owner'
        """, (org, principal)).fetchone():
            raise ValueError("Transfer ownership first")
        db.execute("DELETE FROM directory WHERE org=? AND principal=? AND role='member'",
                   (org, principal))
        db.execute("""
            DELETE FROM members WHERE principal=? AND team IN (SELECT team FROM team_org WHERE org=?)
        """, (principal, org))
    db.execute("INSERT INTO directory_events VALUES(?,?,?,?,?)",
               (org, time.time(), actor, action, principal))

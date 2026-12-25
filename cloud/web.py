"""Private control-plane rehearsal. Run only on a trusted development host."""

import argparse
import hmac
import json
import os
import re
import secrets
import sqlite3
import subprocess
import time
from contextlib import closing
from functools import wraps
from pathlib import Path

from authlib.integrations.base_client.errors import OAuthError
from authlib.integrations.flask_client import OAuth
from flask import send_file, jsonify
from flask import Flask, abort, g, redirect, render_template, request, session, url_for
from flask_wtf.csrf import CSRFProtect
from markupsafe import escape
from opentelemetry import trace
from prometheus_client import (
    CONTENT_TYPE_LATEST,
    CollectorRegistry,
    Counter,
    Histogram,
    generate_latest,
)

import organizations
from workload import Workloads
from control import Workspace
from repositories import resolve


def app_for(root, *, local=False):
    root = Path(root).resolve()
    root.mkdir(mode=0o700, parents=True, exist_ok=True)
    app = Flask(__name__)
    app.config.update(
        SECRET_KEY=secrets.token_hex(32),
        SESSION_COOKIE_SECURE=not local,
        SESSION_COOKIE_SAMESITE="Lax",
        MAX_CONTENT_LENGTH=16384,
        PERMANENT_SESSION_LIFETIME=3600,
        TRUSTED_HOSTS=["127.0.0.1", "localhost"],
    )
    if not local:
        issuer = os.environ["OIDC_ISSUER"]
        origin = os.environ["PUBLIC_ORIGIN"]
        if not issuer.startswith("https://") or not re.fullmatch(
            r"https://[a-zA-Z0-9.-]+", origin
        ):
            raise ValueError("Configure HTTPS issuer and public origin")
        app.config["TRUSTED_HOSTS"] = [origin[8:]]
        app.config["CREATORS"] = {
            json.dumps([issuer, s], separators=(",", ":"))
            for s in json.loads(os.environ["OIDC_TEAM_CREATORS"])
        }
        identity = OAuth(app).register(
            "identity",
            client_id=os.environ["OIDC_CLIENT_ID"],
            client_secret=os.environ["OIDC_CLIENT_SECRET"],
            server_metadata_url=issuer.rstrip("/")
            + "/.well-known/openid-configuration",
            client_kwargs={"scope": "openid"},
        )
    allowed = (
        set(os.getenv("PGARBOR_GITHUB_REPOS", "").lower().split()) if local else set()
    )
    workloads = None if local else Workloads(origin, os.getenv("PGARBOR_WORKLOADS", "{}"))
    CSRFProtect(app)
    registry = CollectorRegistry()
    operations = Counter(
        "pgarbor_operations",
        "Control actions",
        ["action", "outcome"],
        registry=registry,
    )
    duration = Histogram(
        "pgarbor_action_seconds",
        "Operator action latency",
        ["action"],
        registry=registry,
    )
    for name in ("project", "preview", "grant", "recover", "expire", "sync"):
        for state in ("ok", "error"):
            operations.labels(name, state)
    tracer = trace.get_tracer("pgarbor.control")
    with closing(sqlite3.connect(root / "teams.sqlite")) as db:
        db.executescript("""
            CREATE TABLE IF NOT EXISTS teams(id TEXT PRIMARY KEY, name TEXT);
            CREATE TABLE IF NOT EXISTS members(team TEXT, principal TEXT, role TEXT, PRIMARY KEY(team,principal));
            CREATE TABLE IF NOT EXISTS events(team TEXT, at REAL, actor TEXT, action TEXT, outcome TEXT, ms INTEGER);
            CREATE TABLE IF NOT EXISTS environments(team TEXT, project TEXT, branch TEXT, refs TEXT,
              PRIMARY KEY(team,project,branch));
            CREATE TABLE IF NOT EXISTS tracked(team TEXT, project TEXT, refs TEXT, revisions TEXT, branch TEXT,
              PRIMARY KEY(team,project,refs));
            CREATE INDEX IF NOT EXISTS recent ON events(team,at);
        """)

        organizations.initialize(db)

    @app.after_request
    def harden(response):
        response.headers.update(
            {
                "Cache-Control": "no-store",
                "X-Content-Type-Options": "nosniff",
                "Content-Security-Policy": "default-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'self'",
                "Referrer-Policy": "same-origin",
            }
        )
        return response

    @app.get("/metrics")
    def metrics():
        token = os.getenv("PGARBOR_METRICS_TOKEN")
        if not token or not hmac.compare_digest(
            request.headers.get("Authorization", "").encode(),
            ("Bearer " + token).encode(),
        ):
            abort(403)
        return generate_latest(registry), 200, {"Content-Type": CONTENT_TYPE_LATEST}

    @app.get("/login")
    def login():
        if local:
            abort(404)
        return identity.authorize_redirect(origin + url_for("callback"))

    @app.get("/callback")
    def callback():
        if local:
            abort(404)
        try:
            claims = identity.authorize_access_token()["userinfo"]
        except OAuthError:
            retry = escape(url_for("login"))
            return (
                f'Sign-in was canceled or failed. <a href="{retry}">Try again</a>',
                401,
            )
        if claims["iss"] != issuer or not claims["sub"]:
            abort(403)
        session.clear()
        session.permanent = True
        session["actor"] = json.dumps([issuer, claims["sub"]], separators=(",", ":"))
        return redirect(url_for("home"))

    @app.post("/logout")
    def logout():
        session.clear()
        return redirect(url_for("home"))

    @app.before_request
    def scope():
        if request.endpoint in {"login", "callback", "static", "metrics", "logout"}:
            return
        if request.endpoint == "usage_api":
            return
        g.actor = "operator" if local else session.get("actor")
        if not g.actor:
            return redirect(url_for("login"))
        g.db = sqlite3.connect(root / "teams.sqlite")
        g.team = (request.view_args or {}).get("team")
        if g.team:
            member = g.db.execute(
                """SELECT m.role,t.name,o.org FROM members m JOIN teams t ON t.id=m.team
                   JOIN team_org o ON o.team=m.team
                   JOIN directory d ON d.org=o.org AND d.principal=m.principal
                   WHERE m.team=? AND m.principal=?""",
                (g.team, g.actor),
            ).fetchone()
            if not member:
                abort(404)
            g.role, g.name, g.org = member
            if request.method == "POST" and (
                g.role == "viewer"
                or (
                    request.endpoint in {"grant", "expire", "recover", "download"}
                    and g.role != "owner"
                )
            ):
                abort(403)
            g.ws = Workspace(root / g.team, "team")

    @app.teardown_request
    def cleanup(_):
        for key in ["ws", "db"]:
            if key in g:
                g.pop(key).close()

    @app.get("/api/teams/<team>/usage")
    def usage_api(team):
        if not workloads or team not in workloads.rules:
            abort(404)
        auth = request.headers.get("Authorization", "")
        with closing(sqlite3.connect(root / "teams.sqlite")) as db:
            row = db.execute("SELECT org FROM team_org WHERE team=?", (team,)).fetchone()
            if not row or not auth.startswith("Bearer ") or not workloads.allows(team, row[0], auth[7:]):
                abort(403)
            with closing(Workspace(root / team, "team")) as ws:
                result = ws.usage_report()
            with db:
                db.execute("INSERT INTO events VALUES(?,?,?,?,?,?)",
                           (team,time.time(),"github:" + workloads.rules[team]["repository_id"],
                            "usage.read","ok",0))
            return jsonify(result)

    def can_create():
        return local or g.actor in app.config["CREATORS"]

    @app.post("/organizations")
    def new_org():
        if not can_create():
            abort(403)
        name = request.form["name"].strip()
        if not 1 <= len(name) <= 60:
            abort(400)
        with g.db:
            org = organizations.create_org(g.db, name, g.actor)
        return redirect(url_for("home", org=org))

    @app.post("/organizations/<org>/membership")
    def membership(org):
        subject = request.form["subject"].strip()
        if not 1 <= len(subject) <= 255:
            abort(400)
        principal = subject if local else json.dumps([issuer, subject], separators=(",", ":"))
        with g.db:
            g.db.execute("BEGIN IMMEDIATE")
            if not organizations.owns(g.db, org, g.actor):
                abort(404)
            try:
                organizations.change_member(g.db, org, g.actor, principal, request.form["action"])
            except ValueError:
                abort(400)
        return redirect(url_for("home", org=org))

    @app.get("/")
    @app.get("/organizations/<org>")
    @app.get("/teams/<team>")
    def home(team=None, org=None):
        orgs = g.db.execute("""
            SELECT id,name,role FROM organizations JOIN directory ON id=org
            WHERE principal=? ORDER BY name,id
        """, (g.actor,)).fetchall()
        active = g.org if team else org
        if active is None and orgs:
            active = orgs[0][0]
        selected = next((o for o in orgs if o[0] == active), None)
        if active and not selected:
            abort(404)
        owner = selected and selected[2] == "owner"
        teams = g.db.execute(
            """SELECT id,name,role FROM members JOIN teams ON team=id JOIN team_org USING(team)
               WHERE principal=? AND org=? ORDER BY name""",
            (g.actor,active),
        ).fetchall()
        context = {
            "local": local,
            "subject_id": lambda principal: json.loads(principal)[1],
            "teams": teams,
            "allowed": sorted(allowed),
            "can_create": can_create(), "orgs": orgs, "selected": selected,
            "org_owner": owner,
            "directory": g.db.execute(
                "SELECT principal,role FROM directory WHERE org=? ORDER BY role,principal", (active,)
            ).fetchall() if owner else [],
        }
        if team:
            projects = g.ws.db.execute("SELECT id FROM projects").fetchall()
            refs = dict(
                g.db.execute(
                    "SELECT branch,refs FROM environments WHERE team=?", (team,)
                )
            )
            refs.update(
                {
                    branch: " · ".join(
                        f"{ref} @ {sha}"
                        for ref, sha in zip(names.split(), heads.split(), strict=True)
                    )
                    for branch, names, heads in g.db.execute(
                        "SELECT branch,refs,revisions FROM tracked WHERE team=?",
                        (team,),
                    )
                }
            )
            previews = g.ws.db.execute(
                "SELECT project,name,expires FROM previews WHERE closed=0 ORDER BY expires"
            ).fetchall()
            events = g.db.execute(
                "SELECT datetime(at,'unixepoch'),actor,action,outcome,ms FROM events WHERE team=? ORDER BY at DESC LIMIT 30",
                (team,),
            ).fetchall()
            context.update(
                usage=g.ws.usage_report(),
                projects=[row[0] for row in projects],
                refs=refs,
                previews=previews,
                events=events,
                peak=max([1] + [e[4] for e in events]),
                now=time.time(),
                members=g.db.execute(
                    "SELECT principal,role FROM members WHERE team=?", (team,)
                ).fetchall(),
            )
        return render_template("console.html", **context)

    @app.post("/teams")
    def create():
        org = request.form.get("org")
        name = request.form["name"].strip()
        if not 1 <= len(name) <= 60:
            abort(400)
        team = secrets.token_hex(16)
        with g.db:
            g.db.execute("BEGIN IMMEDIATE")
            if org is None:
                if not can_create():
                    abort(403)
                org = organizations.create_org(g.db, name, g.actor)
            elif not organizations.owns(g.db, org, g.actor):
                abort(404)
            g.db.execute("INSERT INTO team_org VALUES(?,?)", (team, org))
            g.db.execute("INSERT INTO teams VALUES(?,?)", (team, name))
            g.db.execute("INSERT INTO members VALUES(?,?,'owner')", (team, g.actor))
        return redirect(url_for("home", team=team))

    def action(path):
        def decorate(fn):
            @app.post("/teams/<team>/" + path)
            @wraps(fn)
            def handle(team):
                start = time.monotonic()
                outcome = "error"
                try:
                    with tracer.start_as_current_span(
                        "pgarbor." + path,
                        record_exception=False,
                        set_status_on_exception=False,
                    ) as span:
                        try:
                            response = fn()
                        except Exception:
                            span.set_status(trace.StatusCode.ERROR)
                            raise
                    outcome = "ok"
                except (
                    ValueError,
                    KeyError,
                    RuntimeError,
                    sqlite3.Error,
                    OSError,
                    subprocess.SubprocessError,
                ) as exc:
                    app.logger.warning(
                        "control action %s failed (%s)", path, type(exc).__name__
                    )
                    if os.getenv("SENTRY_DSN"):
                        import sentry_sdk

                        sentry_sdk.capture_message(
                            "PGArbor action failed: " + path, level="error"
                        )
                finally:
                    elapsed = time.monotonic() - start
                    duration.labels(path).observe(elapsed)
                    operations.labels(path, outcome).inc()
                    with g.db:
                        g.db.execute(
                            "INSERT INTO events VALUES(?,?,?,?,?,?)",
                            (
                                team,
                                time.time(),
                                g.actor,
                                path,
                                outcome,
                                round(elapsed * 1000),
                            ),
                        )
                if outcome == "ok" and response is not None:
                    return response
                return redirect(url_for("home", team=team))

            return handle

        return decorate

    @action("grant")
    def grant():
        subject = request.form["subject"].strip()
        role = request.form["role"]
        if (
            not subject
            or len(subject) > 255
            or role not in {"editor", "viewer", "revoke"}
        ):
            raise ValueError()
        principal = (
            subject if local else json.dumps([issuer, subject], separators=(",", ":"))
        )
        if principal == g.actor:
            raise ValueError()
        with g.db:
            g.db.execute(
                "DELETE FROM members WHERE team=? AND principal=?", (g.team, principal)
            )
            if role != "revoke":
                if not g.db.execute(
                    "SELECT 1 FROM directory WHERE org=? AND principal=?", (g.org, principal)
                ).fetchone():
                    organizations.change_member(g.db, g.org, g.actor, principal, "add")
                if (
                    g.db.execute(
                        "SELECT count(*) FROM members WHERE team=?", (g.team,)
                    ).fetchone()[0]
                    >= g.ws.plan["members"]
                ):
                    raise ValueError()
                g.db.execute(
                    "INSERT INTO members VALUES(?,?,?)", (g.team, principal, role)
                )

    @action("project")
    def project():
        g.ws.create()

    @action("preview")
    def preview():
        project = request.form["project"]
        refs = sorted(set(request.form["refs"].strip().split()))
        if not 1 <= len(refs) <= 10 or not all(
            re.fullmatch(r"[\w.-]{1,60}/[\w.-]{1,100}#[1-9][0-9]{0,9}", r) for r in refs
        ):
            raise ValueError()
        manifest = " ".join(refs)
        if not re.fullmatch(r"[a-zA-Z0-9._-]{1,64}", request.form["revision"]):
            raise ValueError()
        name = g.ws.fork(project, manifest + "@" + request.form["revision"], 86400)
        with g.db:
            g.db.execute(
                "INSERT OR IGNORE INTO environments VALUES(?,?,?,?)",
                (g.team, project, name, manifest),
            )

    @action("sync")
    def sync():
        if not local or not allowed or g.role != "owner":
            abort(403)
        project = request.form["project"]
        g.ws.path(project)
        names, heads = resolve(request.form["refs"], allowed)
        # Keep network calls outside the write transaction. Serialize the
        # local lookup and allocation so repeat requests share one branch.
        with g.db:
            g.db.execute("BEGIN IMMEDIATE")
            key = (g.team, project, names)
            prior = g.db.execute(
                "SELECT revisions,branch FROM tracked WHERE team=? AND project=? AND refs=?",
                key,
            ).fetchone()
            if prior and prior[0] == heads:
                try:
                    g.ws._check(project, prior[1])
                    return
                except KeyError:
                    pass
            if prior:
                # Only retire a branch created by this integration, never a manual fork.
                if heads is None:
                    g.ws.retire(project, prior[1])
                else:
                    g.db.execute(
                        "INSERT OR IGNORE INTO environments VALUES(?,?,?,?)",
                        (
                            g.team,
                            project,
                            prior[1],
                            names + " · previous revision " + prior[0],
                        ),
                    )
            if heads is None:
                g.db.execute(
                    "DELETE FROM tracked WHERE team=? AND project=? AND refs=?", key
                )
                return
            name = g.ws.fork(
                project,
                "github:" + names + "@" + heads + ":" + secrets.token_hex(8),
                86400,
            )
            g.db.execute(
                "INSERT OR REPLACE INTO tracked VALUES(?,?,?,?,?)", (*key, heads, name)
            )

    @action("expire")
    def expire():
        g.ws.expire()

    @app.get("/teams/<team>/usage.json")
    def report(team):
        if g.role != "owner":
            abort(403)
        response = jsonify(g.ws.usage_report())
        response.headers["Content-Disposition"] = "attachment; filename=pgarbor-usage.json"
        return response

    @action("download")
    def download():
        project, branch = request.form["project"], request.form["branch"]
        snapshot = g.ws.export(project, branch)
        # POSIX workers can stream an open file after unlinking its temporary path.
        try:
            stream = snapshot.open("rb")
        finally:
            snapshot.unlink(missing_ok=True)
        try:
            return send_file(stream, as_attachment=True, mimetype="application/octet-stream",
                             download_name=f"{project}-{branch}.pga")
        except Exception:
            stream.close()
            raise

    @action("recover")
    def recover():
        snapshot = g.ws.export(request.form["project"], request.form["branch"])
        try:
            g.ws.restore_copy(snapshot)
        finally:
            snapshot.unlink(missing_ok=True)

    return app


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("root")
    parser.add_argument(
        "--local", action="store_true", help="Single trusted operator, no login"
    )
    args = parser.parse_args()
    if os.getenv("OTEL_EXPORTER_OTLP_ENDPOINT"):
        from opentelemetry.exporter.otlp.proto.http.trace_exporter import (
            OTLPSpanExporter,
        )
        from opentelemetry.sdk.trace import TracerProvider
        from opentelemetry.sdk.trace.export import BatchSpanProcessor

        provider = TracerProvider()
        provider.add_span_processor(BatchSpanProcessor(OTLPSpanExporter()))
        trace.set_tracer_provider(provider)
    if os.getenv("SENTRY_DSN"):
        import sentry_sdk

        sentry_sdk.init(
            default_integrations=False,
            auto_enabling_integrations=False,
            send_default_pii=False,
        )
    app_for(args.root, local=args.local).run(
        host="127.0.0.1", port=8732, threaded=False
    )

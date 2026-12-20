#!/usr/bin/env python3
"""Unit tests for scripts/mcp-connector.py: the RFC 8628 device-flow polling
state machine and `login --device` wiring. Only the HTTP layer is replaced
(injected `post`, patched discovery/form helpers); time is a fake clock.

Run:  python3 scripts/test_mcp_connector.py
"""
import base64
import importlib.util
import io
import json
import os
import sys
import tempfile
import unittest
import urllib.error
from contextlib import redirect_stderr
from unittest import mock

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(HERE)
SRC = os.path.join(HERE, "mcp-connector.py")
PLUGIN_COPY = os.path.join(ROOT, "clients", "claude-code", "citrate-memories", "mcp-connector.py")


def _load():
    spec = importlib.util.spec_from_file_location("mcp_connector", SRC)
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


C = _load()


class FakeTime:
    """A clock that only advances when the code under test sleeps."""

    def __init__(self):
        self.now = 1000.0
        self.sleeps = []

    def clock(self):
        return self.now

    def sleep(self, s):
        self.sleeps.append(s)
        self.now += s


def scripted(*responses):
    """A `post` that returns (or raises) the scripted responses in order and
    records every call's fields."""
    calls = []
    queue = list(responses)

    def post(url, fields):
        calls.append((url, dict(fields)))
        r = queue.pop(0)
        if isinstance(r, BaseException):
            raise r
        return r

    post.calls = calls
    return post


PENDING = (400, {"error": "authorization_pending"})
SLOW = (400, {"error": "slow_down"})
TOKEN = (200, {"id_token": "a.b.c", "refresh_token": "rt-1", "token_type": "Bearer"})


def poll(post, interval=5, expires_in=600, t=None):
    t = t or FakeTime()
    with redirect_stderr(io.StringIO()):
        return C.poll_device_token("https://auth.test/token", "dev-code-1", interval, expires_in,
                                   post=post, sleep=t.sleep, clock=t.clock), t


class PollStateMachine(unittest.TestCase):
    def test_pending_then_token(self):
        post = scripted(PENDING, PENDING, TOKEN)
        tok, t = poll(post)
        self.assertEqual(tok["refresh_token"], "rt-1")
        self.assertEqual(t.sleeps, [5, 5, 5])

    def test_posts_the_device_grant_for_the_memrizz_client(self):
        post = scripted(TOKEN)
        poll(post)
        url, fields = post.calls[0]
        self.assertEqual(url, "https://auth.test/token")
        self.assertEqual(fields, {
            "grant_type": "urn:ietf:params:oauth:grant-type:device_code",
            "device_code": "dev-code-1",
            "client_id": C.CLIENT_ID,
        })

    def test_slow_down_adds_five_seconds_permanently(self):
        post = scripted(PENDING, SLOW, PENDING, SLOW, TOKEN)
        _, t = poll(post)
        self.assertEqual(t.sleeps, [5, 5, 10, 10, 15])

    def test_missing_interval_defaults_to_five(self):
        _, t = poll(scripted(TOKEN), interval=None)
        self.assertEqual(t.sleeps, [5])

    def test_server_interval_is_honored(self):
        _, t = poll(scripted(PENDING, TOKEN), interval=9)
        self.assertEqual(t.sleeps, [9, 9])

    def test_access_denied_stops(self):
        with self.assertRaises(C.DeviceFlowError) as cm:
            poll(scripted(PENDING, (400, {"error": "access_denied"})))
        self.assertIn("declined", str(cm.exception))

    def test_expired_token_stops(self):
        with self.assertRaises(C.DeviceFlowError) as cm:
            poll(scripted((400, {"error": "expired_token"})))
        self.assertIn("expired", str(cm.exception))

    def test_unknown_error_stops_with_detail(self):
        with self.assertRaises(C.DeviceFlowError) as cm:
            poll(scripted((400, {"error": "unauthorized_client",
                                 "error_description": "grant not allowed"})))
        self.assertIn("unauthorized_client", str(cm.exception))
        self.assertIn("grant not allowed", str(cm.exception))

    def test_local_deadline_bounds_an_endless_pending(self):
        post = scripted(*([PENDING] * 100))
        with self.assertRaises(C.DeviceFlowError):
            poll(post, interval=5, expires_in=30)
        # 30 s budget at 5 s per poll: six polls, never a seventh past the deadline.
        self.assertEqual(len(post.calls), 6)

    def test_transport_error_backs_off_and_retries(self):
        post = scripted(urllib.error.URLError("connection reset"), PENDING, TOKEN)
        tok, t = poll(post)
        self.assertEqual(tok["id_token"], "a.b.c")
        self.assertEqual(t.sleeps, [5, 10, 10])

    def test_a_200_carrying_an_error_is_not_a_token(self):
        with self.assertRaises(C.DeviceFlowError):
            poll(scripted((200, {"error": "invalid_grant"})))


def _jwt(claims):
    seg = lambda o: base64.urlsafe_b64encode(json.dumps(o).encode()).rstrip(b"=").decode()
    return f"{seg({'alg': 'RS256'})}.{seg(claims)}.sig"


class DeviceLoginWiring(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.auth_file = os.path.join(self.tmp.name, "nested", "memories-auth.json")
        self.patches = [mock.patch.object(C, "AUTH_FILE", self.auth_file)]
        for p in self.patches:
            p.start()

    def tearDown(self):
        for p in self.patches:
            p.stop()
        self.tmp.cleanup()

    DISCO = {
        "authorization_endpoint": "https://auth.test/auth",
        "token_endpoint": "https://auth.test/token",
        "device_authorization_endpoint": "https://auth.test/device/auth",
        "grant_types_supported": ["authorization_code", "refresh_token",
                                  "urn:ietf:params:oauth:grant-type:device_code"],
    }

    def _run(self, disco, device_resp, token_resp=None):
        id_token = _jwt({"sub": "did:citrate:reed", "email": "reed@citrate.ai", "exp": 4102444800})
        token_resp = token_resp or {"id_token": id_token, "refresh_token": "rt-dev"}
        posts = []

        def fake_post_any(url, fields):
            posts.append((url, dict(fields)))
            return device_resp

        err = io.StringIO()
        with mock.patch.object(C, "_discovery_doc", return_value=disco), \
                mock.patch.object(C, "_post_form_any", side_effect=fake_post_any), \
                mock.patch.object(C, "poll_device_token", return_value=token_resp) as polled, \
                redirect_stderr(err):
            rc = C.do_device_login()
        return rc, posts, polled, err.getvalue()

    def test_success_prints_code_and_stores_the_same_credential_shape(self):
        rc, posts, polled, out = self._run(self.DISCO, (200, {
            "device_code": "dc-1", "user_code": "7458-5450",
            "verification_uri": "https://auth.test/device",
            "verification_uri_complete": "https://auth.test/device?user_code=7458-5450",
            "expires_in": 600,
        }))
        self.assertEqual(rc, 0)
        # The device request reads the endpoint from discovery and uses our client + scope.
        self.assertEqual(posts[0], ("https://auth.test/device/auth",
                                    {"client_id": C.CLIENT_ID, "scope": C.SCOPE}))
        self.assertIn("https://auth.test/device", out)
        self.assertIn("7458-5450", out)
        args = polled.call_args[0]
        self.assertEqual(args[:2], ("https://auth.test/token", "dc-1"))
        self.assertIsNone(args[2])  # no interval sent: the poller applies the RFC default
        with open(self.auth_file) as f:
            saved = json.load(f)
        self.assertEqual(saved["sub"], "did:citrate:reed")
        self.assertEqual(saved["refresh_token"], "rt-dev")
        self.assertEqual(set(saved), {"sub", "id_token", "pq_sig", "refresh_token",
                                      "id_token_exp", "issuer", "client_id", "gateway"})
        self.assertEqual(os.stat(self.auth_file).st_mode & 0o777, 0o600)

    def test_no_device_endpoint_in_discovery_fails_cleanly(self):
        disco = {k: v for k, v in self.DISCO.items() if k != "device_authorization_endpoint"}
        rc, posts, polled, out = self._run(disco, (200, {}))
        self.assertEqual(rc, 2)
        self.assertEqual(posts, [])
        self.assertIn("device_authorization_endpoint", out)
        self.assertFalse(os.path.exists(self.auth_file))

    def test_grant_not_advertised_fails_cleanly(self):
        disco = dict(self.DISCO, grant_types_supported=["authorization_code"])
        rc, posts, _, _ = self._run(disco, (200, {}))
        self.assertEqual(rc, 2)
        self.assertEqual(posts, [])

    def test_client_not_allowed_the_device_grant(self):
        rc, _, polled, out = self._run(self.DISCO, (400, {"error": "unauthorized_client"}))
        self.assertEqual(rc, 2)
        polled.assert_not_called()
        self.assertIn("unauthorized_client", out)

    def test_flow_error_saves_nothing(self):
        disco = self.DISCO
        with mock.patch.object(C, "_discovery_doc", return_value=disco), \
                mock.patch.object(C, "_post_form_any", return_value=(200, {
                    "device_code": "dc", "user_code": "U", "verification_uri": "https://auth.test/device"})), \
                mock.patch.object(C, "poll_device_token",
                                  side_effect=C.DeviceFlowError("sign-in was declined")), \
                redirect_stderr(io.StringIO()):
            self.assertEqual(C.do_device_login(), 2)
        self.assertFalse(os.path.exists(self.auth_file))

    def test_cli_dispatch(self):
        with mock.patch.object(C, "do_device_login", return_value=0) as dev, \
                mock.patch.object(C, "do_login", return_value=0) as browser, \
                mock.patch.object(sys, "argv", ["mcp-connector.py", "login", "--device"]):
            C.main()
        dev.assert_called_once()
        browser.assert_not_called()
        with mock.patch.object(C, "do_device_login", return_value=0) as dev, \
                mock.patch.object(C, "do_login", return_value=0) as browser, \
                mock.patch.object(sys, "argv", ["mcp-connector.py", "login"]):
            C.main()
        browser.assert_called_once()
        dev.assert_not_called()


class PostFormAny(unittest.TestCase):
    def test_http_error_body_is_returned_not_raised(self):
        err = urllib.error.HTTPError("https://auth.test/token", 400, "Bad Request", {},
                                     io.BytesIO(b'{"error":"authorization_pending"}'))
        with mock.patch.object(C, "_post_form", side_effect=err):
            self.assertEqual(C._post_form_any("https://auth.test/token", {}),
                             (400, {"error": "authorization_pending"}))

    def test_non_json_error_body(self):
        err = urllib.error.HTTPError("https://auth.test/token", 502, "Bad Gateway", {},
                                     io.BytesIO(b"<html>upstream</html>"))
        with mock.patch.object(C, "_post_form", side_effect=err):
            status, body = C._post_form_any("https://auth.test/token", {})
        self.assertEqual(status, 502)
        self.assertEqual(body["error"], "http_error")


class PqSignature(unittest.TestCase):
    """The gateway refuses an identity token without its detached ML-DSA-65 half
    (`citrate_pq_sig` in the /token response, sent as `X-Citrate-PQ-Sig`)."""

    FAR = 4102444800

    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.auth_file = os.path.join(self.tmp.name, "memories-auth.json")
        self.patch = mock.patch.object(C, "AUTH_FILE", self.auth_file)
        self.patch.start()

    def tearDown(self):
        self.patch.stop()
        self.tmp.cleanup()

    def _saved(self):
        with open(self.auth_file) as f:
            return json.load(f)

    def test_login_stores_the_signature_that_came_with_the_id_token(self):
        tok = {"id_token": _jwt({"sub": "s1", "exp": self.FAR}), "refresh_token": "rt",
               "citrate_pq_sig": "prot.sig-1"}
        with redirect_stderr(io.StringIO()):
            self.assertEqual(C._store_login(tok), 0)
        self.assertEqual(self._saved()["pq_sig"], "prot.sig-1")

    def test_login_without_a_signature_warns_and_stores_empty(self):
        err = io.StringIO()
        with redirect_stderr(err):
            rc = C._store_login({"id_token": _jwt({"sub": "s1", "exp": self.FAR}),
                                 "refresh_token": "rt"})
        self.assertEqual(rc, 0)
        self.assertEqual(self._saved()["pq_sig"], "")
        self.assertIn("citrate_pq_sig", err.getvalue())

    def test_cached_token_is_returned_with_its_own_signature(self):
        auth = {"sub": "s1", "id_token": "cached", "pq_sig": "prot.sig-1",
                "id_token_exp": self.FAR, "refresh_token": "rt"}
        with mock.patch.object(C, "_post_form") as post:
            self.assertEqual(C._fresh_id_token(auth), ("cached", "s1", "prot.sig-1"))
        post.assert_not_called()

    def test_refresh_replaces_the_signature_together_with_the_token(self):
        new = _jwt({"sub": "s1", "exp": self.FAR})
        auth = {"sub": "s1", "id_token": "old", "pq_sig": "prot.sig-old",
                "id_token_exp": 1, "refresh_token": "rt-1"}
        resp = {"id_token": new, "refresh_token": "rt-2", "citrate_pq_sig": "prot.sig-new"}
        with mock.patch.object(C, "_discover", return_value=("a", "https://auth.test/token")), \
                mock.patch.object(C, "_post_form", return_value=resp):
            self.assertEqual(C._fresh_id_token(auth), (new, "s1", "prot.sig-new"))
        saved = self._saved()
        self.assertEqual((saved["id_token"], saved["pq_sig"], saved["refresh_token"]),
                         (new, "prot.sig-new", "rt-2"))

    def test_a_pre_signature_login_file_is_refreshed_not_sent_unsigned(self):
        # A credential file written before this change has a still-valid id_token
        # and no pq_sig. Sending it would be a certain 401, so it refreshes first.
        new = _jwt({"sub": "s1", "exp": self.FAR})
        auth = {"sub": "s1", "id_token": "unsigned", "id_token_exp": self.FAR,
                "refresh_token": "rt-1"}
        resp = {"id_token": new, "citrate_pq_sig": "prot.sig-new"}
        with mock.patch.object(C, "_discover", return_value=("a", "https://auth.test/token")), \
                mock.patch.object(C, "_post_form", return_value=resp) as post:
            self.assertEqual(C._fresh_id_token(auth), (new, "s1", "prot.sig-new"))
        self.assertEqual(post.call_args[0][1]["grant_type"], "refresh_token")

    def test_refresh_without_a_signature_fails_with_a_clear_message(self):
        auth = {"sub": "s1", "id_token": "old", "pq_sig": "prot.sig-old",
                "id_token_exp": 1, "refresh_token": "rt-1"}
        resp = {"id_token": _jwt({"sub": "s1", "exp": self.FAR})}
        with mock.patch.object(C, "_discover", return_value=("a", "https://auth.test/token")), \
                mock.patch.object(C, "_post_form", return_value=resp):
            with self.assertRaises(RuntimeError) as cm:
                C._fresh_id_token(auth)
        self.assertIn("citrate_pq_sig", str(cm.exception))

    def _sent_headers(self, *args):
        seen = {}

        class Resp:
            def __enter__(self): return self
            def __exit__(self, *a): return False
            def read(self): return b"{}"

        def fake_urlopen(req, timeout=None):
            seen.update({k.lower(): v for k, v in req.header_items()})
            return Resp()

        with mock.patch.object(C.urllib.request, "urlopen", side_effect=fake_urlopen):
            C._forward("https://gw.test/mcp/u/s1", *args)
        return seen

    def test_forward_sends_the_signature_header_next_to_the_bearer(self):
        h = self._sent_headers("idtok", "{}", "prot.sig-1")
        self.assertEqual(h["authorization"], "Bearer idtok")
        self.assertEqual(h["x-citrate-pq-sig"], "prot.sig-1")

    def test_forward_omits_the_header_for_a_legacy_connect_token(self):
        self.assertNotIn("x-citrate-pq-sig", self._sent_headers("connect-token", "{}", None))

    def test_legacy_env_credentials_carry_no_signature(self):
        with mock.patch.dict(os.environ, {"MEM_CONNECT_TOKEN": "ct", "MEM_USER_SUB": "s9"}):
            self.assertEqual(C._resolve_auth()(), ("ct", "s9", None))

    def test_a_401_tells_the_person_to_sign_in_again(self):
        self.assertIn("login", C._gateway_error_hint(401))
        self.assertEqual(C._gateway_error_hint(500), "")


class PluginCopy(unittest.TestCase):
    def test_plugin_bundles_the_same_connector(self):
        with open(SRC, "rb") as a, open(PLUGIN_COPY, "rb") as b:
            self.assertEqual(a.read(), b.read(),
                             "clients/claude-code/citrate-memories/mcp-connector.py must equal "
                             "scripts/mcp-connector.py; copy it over")


if __name__ == "__main__":
    unittest.main(verbosity=2)

"""Check the boundary's own decisions. Only a hosted run proves that the system enforces them."""

import socket
import threading
import unittest
from unittest.mock import patch

import deny_npm


class DenyNpm(unittest.TestCase):
    def test_only_listed_https_hosts_are_allowed(self):
        for target in ("github.com:443", "GitHub.com:443", "us.aws.cdn.hf.co:443"):
            self.assertTrue(deny_npm.allowed(target), target)
        for target in ("registry.npmjs.org:443", "104.16.0.34:443", "[2606:4700::6810:22]:443", "github.com:80", "github.com",
                       "npm.pkg.github.com:443", "github.com.example.org:443", "evilhf.co:443", "x.hf.co.example.org:443", ""):
            self.assertFalse(deny_npm.allowed(target), target)

    def test_the_proxy_refuses_without_connecting_and_tunnels_an_allowed_host(self):
        server = deny_npm.ThreadingHTTPServer(("127.0.0.1", 0), deny_npm.Proxy)
        threading.Thread(target=server.serve_forever, daemon=True).start()
        self.addCleanup(server.server_close)
        self.addCleanup(server.shutdown)
        here, there = socket.socketpair()
        self.addCleanup(there.close)

        def ask(target, early=b""):
            client = connect(server.server_address)
            self.addCleanup(client.close)
            client.settimeout(5)
            client.sendall(f"CONNECT {target} HTTP/1.1\r\n\r\n".encode() + early)
            return client, client.recv(4096).split(b"\r\n")[0]

        connect = socket.create_connection
        with (patch.object(deny_npm.Proxy, "decisions", {}) as decisions,
              patch.object(deny_npm.socket, "create_connection", return_value=here) as upstream):
            for _ in range(2):
                self.assertIn(b" 403 ", ask("registry.npmjs.org:443")[1])
            upstream.assert_not_called()
            client, status = ask("github.com:443", early=b"ping")
            self.assertIn(b" 200 ", status)
            upstream.assert_called_once_with(("github.com", 443), timeout=30)
            there.settimeout(5)
            self.assertEqual(there.recv(4), b"ping")
            there.sendall(b"pong")
            self.assertEqual(client.recv(4), b"pong")
            self.assertEqual(decisions, {"registry.npmjs.org:443": {"decision": "deny", "count": 2},
                                         "github.com:443": {"decision": "allow", "count": 1}})

    def test_a_leak_a_blocked_host_or_an_unreachable_npm_fails(self):
        outside = {"npm at 1": [True, "200"], "npm at ::1": [False, "no route"]}
        inside = {"npm at 1": [False, "refused"], "npm by proxy": [False, "403"], "allowed github.com": [True, "200"]}
        self.assertEqual(deny_npm.problems(outside, inside, inside), [])
        for name in inside:
            wrong = {**inside, name: [not inside[name][0], "changed"]}
            self.assertEqual(deny_npm.problems(outside, wrong, inside), [f"before: {name}: changed"])
            self.assertEqual(deny_npm.problems(outside, inside, wrong), [f"after: {name}: changed"])
        self.assertEqual(len(deny_npm.problems({"npm at 1": [False, "no route"]}, inside, inside)), 1)


if __name__ == "__main__":
    unittest.main()

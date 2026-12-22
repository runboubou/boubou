"""Run a command that reaches only the listed HTTPS hosts, and prove before and after that npm is not one.

A step of the native workflow runs itself again in here: python3 deny_npm.py COMMAND ...
The rules cover the command's own processes. The machine's network settings stay as they are.
"""

import json
import os
import re
import socket
import ssl
import subprocess
import sys
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

NPM = "registry.npmjs.org"
# Everything the covered steps may contact. Each host is also checked to be reachable.
HOSTS = ["github.com", "api.github.com", "raw.githubusercontent.com", "release-assets.githubusercontent.com",
         "huggingface.co", "index.crates.io", "static.crates.io", "pypi.org", "files.pythonhosted.org"]
SUFFIX = ".hf.co"  # Hugging Face's download host varies by region.
# Seatbelt rules apply in order. The command keeps files, Unix sockets and loopback, but not the system resolver.
SEATBELT = """(version 1) (allow default) (deny network-outbound) (allow network-outbound (remote unix-socket))
(deny network-outbound (literal "/private/var/run/mDNSResponder")) (allow network-outbound (remote ip "localhost:*"))"""


def allowed(target):
    host, _, port = target.lower().rpartition(":")
    return port == "443" and (host in HOSTS or host.endswith(SUFFIX))


class Proxy(BaseHTTPRequestHandler):
    """Tunnels to the listed hosts, and counts every request."""

    # Unbuffered, so that bytes a client sends right after its CONNECT stay in the socket for the tunnel.
    rbufsize = 0
    decisions = {}
    lock = threading.Lock()

    def log_message(self, *args):
        pass

    def do_CONNECT(self):
        decision = "allow" if allowed(self.path) else "deny"
        with self.lock:
            self.decisions.setdefault(self.path, {"decision": decision, "count": 0})["count"] += 1
        if decision == "deny":
            return self.send_error(403)
        try:
            upstream = socket.create_connection((self.path.rpartition(":")[0], 443), timeout=30)
        except OSError:
            return self.send_error(502)
        upstream.settimeout(None)
        self.send_response(200)
        self.end_headers()
        threading.Thread(target=copy, args=(self.connection, upstream), daemon=True).start()
        copy(upstream, self.connection)
        self.close_connection = True


def copy(source, target):
    try:
        while data := source.recv(1 << 16):
            target.sendall(data)
    except OSError:
        pass
    for end in (source, target):
        try:
            end.shutdown(socket.SHUT_RDWR)
        except OSError:
            pass


def confined(command, env):
    if sys.platform == "darwin":
        return ["/usr/bin/sandbox-exec", "-p", SEATBELT, *command]
    # 127.0.0.53, systemd's resolver, is not in the allow list. Docker's socket would lead out of the unit.
    return ["sudo", "systemd-run", "--wait", "--pipe", "--collect", "--quiet", f"--uid={os.getuid()}",
            f"--gid={os.getgid()}", f"--working-directory={os.getcwd()}", "-pIPAddressDeny=any",
            "-pIPAddressAllow=127.0.0.1 ::1", "-pNoNewPrivileges=yes",
            "-pInaccessiblePaths=-/run/docker.sock -/run/systemd/resolve",
            *(f"--setenv={name}={value}" for name, value in env.items()), "--", *command]


def https(sock, host):
    with ssl.create_default_context().wrap_socket(sock, server_hostname=host) as tls:
        tls.sendall(f"HEAD / HTTP/1.1\r\nHost: {host}\r\nUser-Agent: boubou-check\r\nConnection: close\r\n\r\n".encode())
        return tls.recv(64).split(b"\r\n")[0].decode()


def tunnel(port, host, name=None):
    sock = socket.create_connection(("127.0.0.1", port), 10)
    sock.settimeout(40)
    sock.sendall(f"CONNECT {host}:443 HTTP/1.1\r\n\r\n".encode())
    reply = sock.recv(4096).split(b"\r\n")[0].decode()
    if " 200" not in reply:
        raise OSError(reply)
    return https(sock, name or host)


def dns(server):
    query = b"\0\7\1\0\0\1\0\0\0\0\0\0" + b"".join(bytes([len(p)]) + p.encode() for p in NPM.split(".")) + b"\0\0\1\0\1"
    with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as sock:
        sock.settimeout(5)
        sock.sendto(query, (server, 53))
        return f"{len(sock.recv(512))} byte answer"


def probe(port, addresses):
    """[reached, detail] for each route to npm and, through the proxy, for each listed host."""
    routes = {f"npm at {a}": lambda a=a: https(socket.create_connection((a, 443), 8), NPM) for a in addresses}
    routes |= {"npm by system DNS": lambda: f"{len(socket.getaddrinfo(NPM, 443))} addresses",
               "npm by DNS at 1.1.1.1": lambda: dns("1.1.1.1")}
    if port:
        routes |= {"npm by proxy": lambda: tunnel(port, NPM),
                   "npm by proxy and address": lambda: tunnel(port, addresses[0], NPM)}
        routes |= {f"allowed {host}": lambda host=host: tunnel(port, host) for host in HOSTS}
    results = {}
    for name, route in routes.items():
        try:
            results[name] = [True, route()]
        except OSError as error:
            results[name] = [False, f"{type(error).__name__}: {error}"]
    return results


def problems(outside, before, after):
    found = [f"{when}: {name}: {detail}" for when, results in (("before", before), ("after", after))
             for name, (reached, detail) in results.items() if reached != name.startswith("allowed ")]
    if not any(reached for name, (reached, _) in outside.items() if name.startswith("npm at ")):
        found.append("npm was unreachable even outside the boundary, so the refusals prove nothing")
    return found


def addresses():
    """One address of npm for IPv4 and one for IPv6, if it has any."""
    found = []
    for family in (socket.AF_INET, socket.AF_INET6):
        try:
            found.append(min(a[4][0] for a in socket.getaddrinfo(NPM, 443, family)))
        except socket.gaierror:
            pass
    return found


def main():
    if sys.argv[1] == "--probe":
        return print(json.dumps(probe(int(sys.argv[2]), sys.argv[3:])))
    command = sys.argv[1:]
    report = Path(os.environ["RUNNER_TEMP"], "npm-denied", os.environ["GITHUB_ACTION"] + ".json")
    server = ThreadingHTTPServer(("127.0.0.1", 0), Proxy)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    # systemd-run refuses names such as those of exported shell functions.
    env = {name: value for name, value in os.environ.items()
           if re.fullmatch(r"[A-Za-z_]\w*", name) and not name.lower().endswith("_proxy")}
    env["HTTPS_PROXY"] = f"http://127.0.0.1:{server.server_port}"
    npm = addresses()
    if not npm:
        sys.exit("npm has no address outside the boundary, so a refusal would prove nothing")

    def inside():
        return json.loads(subprocess.check_output(confined(
            [sys.executable, "-I", "-B", str(Path(__file__).resolve()), "--probe", str(server.server_port), *npm], env), env=env))

    outside, before = probe(0, npm), inside()
    probed = json.loads(json.dumps(Proxy.decisions))
    status = subprocess.run(confined(command, env), env=env).returncode
    used = {target: {**entry, "count": count} for target, entry in Proxy.decisions.items()
            if (count := entry["count"] - probed.get(target, {"count": 0})["count"])}
    after = inside()
    found = problems(outside, before, after)
    report.parent.mkdir(exist_ok=True)
    report.write_text(json.dumps({"commit": os.environ["GITHUB_SHA"], "exit": status, "problems": found, "proxy": used,
                                  "outside": outside, "before": before, "after": after}, indent=2) + "\n")
    print("\n".join(found) or f"npm was refused on every route. All {len(HOSTS)} listed hosts were reachable.", file=sys.stderr)
    for target, entry in sorted(used.items()):
        print(f"{entry['decision']} {target} x{entry['count']}", file=sys.stderr)
    sys.exit(status or bool(found))


if __name__ == "__main__":
    main()

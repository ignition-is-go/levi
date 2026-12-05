#!/usr/bin/env python3
"""Check workflow privacy and exercise the private network gate without network access."""
import ipaddress
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import unittest

WORKFLOWS = Path(__file__).resolve().parents[1] / "workflows"
PRIVATE_NETWORKS = tuple(map(ipaddress.ip_network, (
    "10.0.0.0/8", "172.16.0.0/12", "192.168.0.0/16", "100.64.0.0/10", "169.254.0.0/16",
)))
IPV4 = re.compile(r"(?<![\w.])(?:[0-9]{1,3}\.){3}[0-9]{1,3}(?![\w.])")
CACHE_VAR = re.compile(r"\bvars\.[A-Z0-9_]*(?:CACHE|S3)[A-Z0-9_]*(?:ENDPOINT|BUCKET)[A-Z0-9_]*\b", re.I)
RAW_TOPOLOGY = re.compile(
    r"^\s*(?:uname\s+-[a-z]*a\b|hostname(?:\s|$)|findmnt\b|systemd-detect-virt\b|"
    r"(?:sudo\s+-n\s+)?id(?:\s|$)|ip\s+(?:addr(?:ess)?|route)\b|"
    r"cat\s+/proc/(?:[0-9]+|self)/(?:cgroup|mounts|mountinfo)\b|"
    r"sccache\s+--show-stats\b|df\b(?![^\n]*--output=(?:size|used|avail|pcent)(?:,(?:size|used|avail|pcent))*(?:\s|$)))"
)
RUN = re.compile(r"^(\s*)(?:- )?run:\s*(.*)$")
RUN_BLOCK = re.compile(r"^[|>][1-9+-]*(?:\s+#.*)?$")


def selected_workflows():
    return sorted(path for path in WORKFLOWS.iterdir() if path.suffix in (".yaml", ".yml"))


def run_blocks(lines):
    """Return the bodies of inline and block run keys in workflow source."""
    for index, line in enumerate(lines):
        match = RUN.match(line)
        if not match:
            continue
        value = match[2]
        if not RUN_BLOCK.fullmatch(value):
            yield index, value
            continue
        parent = len(match[1]) + (2 if line.lstrip().startswith("- ") else 0)
        end = index + 1
        while end < len(lines) and (not lines[end].strip() or len(lines[end]) - len(lines[end].lstrip()) > parent):
            end += 1
        block = lines[index + 1:end]
        indent = min((len(row) - len(row.lstrip()) for row in block if row.strip()), default=0)
        yield index, "\n".join(row[indent:] for row in block)


def private_gate(marker, env_name):
    candidates = []
    for path in selected_workflows():
        lines = path.read_text().splitlines()
        for index, script in run_blocks(lines):
            if marker not in script:
                continue
            step = index
            while step >= 0 and not lines[step].lstrip().startswith("- name:"):
                step -= 1
            assert step >= 0, "network gate must belong to a named step"
            assert any(re.fullmatch(
                rf"\s*{env_name}:\s*\$\{{\{{\s*secrets\.[A-Z0-9_]+\s*\}}\}}\s*", row
            ) for row in lines[step:index]), "network gate must receive targets through a secret"
            candidates.append(script)
    assert len(candidates) == 1, "expected one private network gate"
    return candidates[0]


# Test destinations are synthetic. The mocks never execute the Bash command
# passed to timeout or send the request passed to curl.
MOCK = """import os
from pathlib import Path
import sys

command = Path(sys.argv[0]).name
args = sys.argv[1:]
with Path(os.environ["CALLS"]).open("a") as calls:
    if command == "timeout" and args[:3] == ["3", "bash", "-c"] and len(args) == 4:
        target = args[3].removeprefix("</dev/tcp/")
        calls.write(target + "\\n")
        if target == os.environ["REACHABLE"]:
            sys.exit(0)
        print(target, file=sys.stderr)
        sys.exit(int(os.environ["TIMEOUT_EXIT"]))
    if command == "curl" and args[-1:] == ["https://api.github.com/meta"]:
        calls.write("public\\n")
        sys.exit(0)
    if command == "curl" and args[-1:] == [os.environ.get("PRIVATE_API_URL")]:
        calls.write("private-api\\n")
        print(args[-1], file=sys.stderr)
        sys.exit(int(os.environ["CURL_EXIT"]))
sys.exit(99)
"""


class WorkflowPrivacy(unittest.TestCase):
    def test_workflows_do_not_report_private_infrastructure(self):
        for path in selected_workflows():
            lines = path.read_text().splitlines()
            for index, line in enumerate(lines, 1):
                where = f"{path.name}:{index}"
                for match in IPV4.finditer(line):
                    try:
                        address = ipaddress.ip_address(match[0])
                    except ValueError:
                        continue
                    self.assertFalse(any(address in net for net in PRIVATE_NETWORKS), f"{where}: private IPv4 literal")
                self.assertFalse(CACHE_VAR.search(line), f"{where}: cache endpoint or bucket supplied through vars")
            for index, script in run_blocks(lines):
                self.assertFalse(any(RAW_TOPOLOGY.search(line) for line in script.splitlines()),
                                 f"{path.name}:{index + 1}: raw topology command")

    def execute(self, script, env):
        with tempfile.TemporaryDirectory(prefix="ci-privacy-") as directory:
            root = Path(directory)
            for name in ("timeout", "curl"):
                mock = root / name
                mock.write_text(f"#!{sys.executable}\n{MOCK}")
                mock.chmod(0o700)
            calls = root / "calls"
            result = subprocess.run(
                ["/bin/bash", "--noprofile", "--norc", "-c", script],
                env={"PATH": str(root), "CALLS": str(calls), **env},
                capture_output=True, text=True, timeout=5, cwd=root,
            )
            return result, calls.read_text().splitlines() if calls.exists() else []

    def execute_gate(self, targets, reachable="", timeout_exit=124):
        return self.execute(private_gate("/dev/tcp/$host/$port", "PRIVATE_TARGETS"),
                            {"PRIVATE_TARGETS": targets, "REACHABLE": reachable, "TIMEOUT_EXIT": str(timeout_exit)})

    def execute_private_api(self, url, curl_exit):
        script = private_gate('"$PRIVATE_API_URL"', "PRIVATE_API_URL")
        marker = "https://api.github.com/meta >/dev/null\n"
        self.assertIn(marker, script)
        # Start after the public request so the acceptance job's marker writes
        # and runner filesystem checks are outside the fixture.
        tail = "set -euo pipefail\n" + script.split(marker, 1)[1]
        return self.execute(tail, {"PRIVATE_API_URL": url, "CURL_EXIT": str(curl_exit)})

    def test_private_api_checks_curl_outcome_without_printing_the_url(self):
        url = "https://test-private.invalid:443/"
        for exit_code, message in (
            (7, ""), (28, ""), (0, "::error::Private Kubernetes API was reachable"),
            (3, "::error::Private API probe could not run"),
        ):
            with self.subTest(exit_code=exit_code):
                result, calls = self.execute_private_api(url, exit_code)
                self.assertEqual(result.returncode == 0, not message)
                self.assertEqual(calls, ["private-api"])
                self.assertEqual(result.stdout.strip(), message)
                self.assertEqual(result.stderr, "")

    def test_private_api_requires_a_well_formed_secret(self):
        for url in ("", "https://test-private.invalid/", "http://test-private.invalid:443/",
                    "https://test-private.invalid:0/", "https://test-private.invalid:65536/",
                    "https://test-private.invalid:443/path"):
            with self.subTest(url=url):
                result, calls = self.execute_private_api(url, 7)
                self.assertNotEqual(result.returncode, 0)
                self.assertEqual(calls, [])
                self.assertEqual(result.stdout + result.stderr, "")

    def test_blocked_private_network_leaves_public_network_available(self):
        targets = [f"test-private-{index}.invalid 443" for index in range(6)]
        for exit_code in (1, 124):
            with self.subTest(exit_code=exit_code):
                result, calls = self.execute_gate("\n".join(targets), timeout_exit=exit_code)
                self.assertEqual(result.returncode, 0)
                self.assertEqual(calls, [row.replace(" ", "/") for row in targets] + ["public"])
                self.assertEqual(result.stdout + result.stderr, "")

    def test_private_network_requires_timeout_to_run_the_probe(self):
        for exit_code in (125, 126, 127):
            with self.subTest(exit_code=exit_code):
                result, calls = self.execute_gate("test-private.invalid 443", timeout_exit=exit_code)
                self.assertNotEqual(result.returncode, 0)
                self.assertEqual(calls, ["test-private.invalid/443"])
                self.assertEqual(result.stdout.strip(), "::error::Private endpoint probe could not run")
                self.assertEqual(result.stderr, "")

    def test_any_reachable_target_fails_without_printing_it(self):
        targets = [f"test-private-{index}.invalid 443" for index in range(6)]
        expected = [row.replace(" ", "/") for row in targets]
        for index, target in enumerate(expected):
            with self.subTest(index=index):
                result, calls = self.execute_gate("\n".join(targets), target)
                self.assertNotEqual(result.returncode, 0)
                self.assertEqual(calls, expected[:index + 1])
                self.assertEqual(result.stdout.strip(), "::error::Private endpoint is reachable")
                self.assertEqual(result.stderr, "")

    def test_missing_or_malformed_targets_fail_without_probing(self):
        for value in ("", " ", "test-private.invalid", "test-private.invalid 0",
                      "test-private.invalid 65536", "test-private.invalid 443 extra",
                      "test-private.invalid wrong-port", "test-private.invalid/extra 443"):
            with self.subTest(value=value):
                result, calls = self.execute_gate(value)
                self.assertNotEqual(result.returncode, 0)
                self.assertEqual(calls, [])
                self.assertEqual(result.stdout + result.stderr, "")


if __name__ == "__main__":
    unittest.main()

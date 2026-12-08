import json
import os
import tempfile
import unittest
from pathlib import Path

from tabularium.redact import (
    is_secret_filename,
    redact_json_row,
    redact_secrets,
    redact_text_bytes,
    scan_for_secrets,
    scan_path_for_secrets,
)


class RedactTests(unittest.TestCase):
    def test_provider_tokens_and_keys_are_redacted(self):
        samples = [
            "sk-ant-api03-1234567890abcdef1234567890abcdef",
            "sk-proj-abcdefghijklmnopqrstuvwxyz123456",
            "ghp_1234567890abcdefghij1234567890abcdef",
            "AKIAIOSFODNN7EXAMPLE",
            "AIzaSyDummyKeyValue1234567890abcdefghijk",
            "hf_abcdefghijklmnopqrstuvwxyz123456",
            "whsec_1234567890abcdef1234567890",
            "https://hooks.slack.com/services/T00000000/B00000000/XXXXXXXXXXXXXXXXXXXX",
            "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.SflKxwRJSMeKKF2QT4fwpMeJf36POk6yJV_adQssw5c",
            "https://alice:supersecret99@example.com/repo.git",
            "postgres://alice:p@ssw0rd123@db.example.com:5432/app",
            "Authorization: Bearer abcdefghijklmnopqrstuvwxyz123456",
            "TABULARIUM_TOKEN=my_super_secret_value_12345",
            "password=SecretSauce12345",
            "PASSWORD=$uper$ecret99",
            'password="P@ss(word)123"',
            "mysql --password mysecretpass99",
            "-----BEGIN RSA PRIVATE KEY-----\nMIIEowIBAAKCAQEA\n-----END RSA PRIVATE KEY-----",
        ]
        for secret in samples:
            cleaned = redact_secrets(f"prefix {secret} suffix")
            self.assertNotIn(secret, cleaned)
            self.assertIn("[REDACTED:", cleaned)

        non_cred_url = "http://localhost:3000,foo@bar.com"
        self.assertEqual(redact_secrets(non_cred_url), non_cred_url)

        nested_row = json.dumps({"payload_json": json.dumps({"cmd": "export api_key=SuperNestedKey99999"})})
        scrubbed_row = redact_json_row(nested_row)
        self.assertNotIn("SuperNestedKey99999", scrubbed_row)
        self.assertIn("[REDACTED:SECRET]", scrubbed_row)

    def test_secret_filenames_and_bytes_redaction(self):
        for name in (".env", ".env.production", ".netrc", ".npmrc", ".pgpass", "server.key", "credentials.json", "rclone.conf", "kubeconfig"):
            self.assertTrue(is_secret_filename(name), name)
        self.assertFalse(is_secret_filename("session.jsonl"))

        raw_txt = b"api_key=super_secret_token_99999\nhello world\n"
        self.assertIn(b"[REDACTED:", redact_text_bytes(raw_txt, "hash@v2"))
        self.assertIn(b"[REDACTED:", redact_text_bytes(raw_txt, "main.rs"))

        bad_utf8 = b"\xff\xfe api_key=badutf8_secret_99999\n"
        scrubbed_bad = redact_text_bytes(bad_utf8, "terminal.log")
        self.assertNotIn(b"badutf8_secret_99999", scrubbed_bad)
        self.assertIn(b"[REDACTED:", scrubbed_bad)

        binary = b"\x89PNG\r\n\x1a\n\x00\x00sk-ant-api03-1234567890abcdef1234"
        self.assertEqual(redact_text_bytes(binary, "image.png"), binary)

    def test_normal_code_has_no_false_positives(self):
        text = "def compute_total(items: list[int]) -> int:\n    return sum(items)\n"
        self.assertEqual(redact_secrets(text), text)
        self.assertEqual(scan_for_secrets(text), [])

    def test_scan_path_skips_pycache_git_and_binaries(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "__pycache__").mkdir()
            (root / "__pycache__" / "mod.cpython-313.pyc").write_bytes(
                b"\x00\x00token=SuperSecretBytecode123456\x00"
            )
            (root / ".git").mkdir()
            (root / ".git" / "config").write_text("token=GitDirIgnored123456\n", encoding="utf-8")
            (root / "blob.bin").write_bytes(b"\x89PNG\r\n\x1a\n\x00token=BinaryIgnored123456")
            (root / "clean.py").write_text("x = 1\n", encoding="utf-8")

            clean_report = scan_path_for_secrets(root)
            self.assertEqual(clean_report["scanned_files"], 1)
            self.assertEqual(clean_report["findings"], [])

            (root / "leak.txt").write_text("api_key=RealTextLeak999999\n", encoding="utf-8")
            leak_report = scan_path_for_secrets(root)
            self.assertEqual(leak_report["scanned_files"], 2)
            self.assertEqual(len(leak_report["findings"]), 1)
            self.assertTrue(leak_report["findings"][0]["path"].endswith("leak.txt"))


if __name__ == "__main__":
    unittest.main()

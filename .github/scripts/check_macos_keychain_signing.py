import datetime
import hashlib
import json
import plistlib
import subprocess
import sys
import tempfile
from pathlib import Path

PROFILE_NAME = "embedded.provisionprofile"
APPLICATION_IDENTIFIER = "com.apple.application-identifier"
TEAM_IDENTIFIER = "com.apple.developer.team-identifier"
KEYCHAIN_GROUPS = "keychain-access-groups"


def plist_inside_profile(data):
    start = data.find(b"<?xml")
    end = data.find(b"</plist>", start)
    if start < 0 or end < 0:
        return None
    return plistlib.loads(data[start:end + len(b"</plist>")])


def verified_profile(path):
    result = subprocess.run(["/usr/bin/security", "cms", "-D", "-i", str(path)], capture_output=True)
    if result.returncode != 0:
        return None
    return plistlib.loads(result.stdout)


def entitlement_problems(entitlements, bundle_identifier):
    problems = []
    team = entitlements.get(TEAM_IDENTIFIER)
    if not isinstance(team, str) or not team:
        return [f"{TEAM_IDENTIFIER} is missing"]
    expected = f"{team}.{bundle_identifier}"
    if entitlements.get(APPLICATION_IDENTIFIER) != expected:
        problems.append(f"{APPLICATION_IDENTIFIER} is not {expected}")
    if entitlements.get(KEYCHAIN_GROUPS) != [expected]:
        problems.append(f"{KEYCHAIN_GROUPS} is not exactly [{expected}]")
    return problems


def profile_problems(profile, entitlements, bundle_identifier, now):
    if profile is None:
        return [f"{PROFILE_NAME} is missing or unreadable"]
    problems = []
    team = entitlements.get(TEAM_IDENTIFIER)
    expected = f"{team}.{bundle_identifier}"
    claims = profile.get("Entitlements", {})
    if not {"OSX", "macOS"} & set(profile.get("Platform", ())):
        problems.append("the profile is not a macOS profile")
    if profile.get("ProvisionsAllDevices") is not True or profile.get("ProvisionedDevices"):
        problems.append("the profile is not a Developer ID profile")
    if profile.get("TeamIdentifier") != [team]:
        problems.append("the profile belongs to another team")
    if claims.get(APPLICATION_IDENTIFIER) != expected:
        problems.append(f"the profile is not for {expected}")
    if claims.get(TEAM_IDENTIFIER) != team:
        problems.append("the profile team entitlement differs")
    allowed = set(claims.get(KEYCHAIN_GROUPS, ()))
    for group in entitlements.get(KEYCHAIN_GROUPS, ()):
        if group not in allowed and f"{team}.*" not in allowed:
            problems.append(f"the profile does not allow the Keychain group {group}")
    expiry = profile.get("ExpirationDate")
    if not isinstance(expiry, datetime.datetime) or expiry.replace(tzinfo=datetime.timezone.utc) <= now:
        problems.append("the profile has expired")
    return problems


def check_config(root):
    root = Path(root)
    tauri = root / "app/src-tauri"
    config = json.loads((tauri / "tauri.conf.json").read_text())
    bundle_identifier = config.get("identifier")
    mac = config.get("bundle", {}).get("macOS", {})
    if not mac.get("entitlements"):
        return ["bundle.macOS.entitlements is not set"]
    entitlements = plistlib.loads((tauri / mac["entitlements"]).read_bytes())
    problems = entitlement_problems(entitlements, bundle_identifier)
    source = mac.get("files", {}).get(f"{PROFILE_NAME}")
    profile = None
    if source and (tauri / source).is_file():
        profile = plist_inside_profile((tauri / source).read_bytes())
    if problems:
        return problems
    return profile_problems(profile, entitlements, bundle_identifier, datetime.datetime.now(datetime.timezone.utc))


def signing_certificate_sha1(app):
    with tempfile.TemporaryDirectory() as folder:
        prefix = Path(folder) / "certificate"
        subprocess.run(["/usr/bin/codesign", "-d", f"--extract-certificates={prefix}", str(app)],
                       capture_output=True, check=True)
        return hashlib.sha1(Path(f"{prefix}0").read_bytes()).hexdigest().upper()


def check_app(app):
    app = Path(app)
    info = plistlib.loads((app / "Contents/Info.plist").read_bytes())
    bundle_identifier = info.get("CFBundleIdentifier")
    result = subprocess.run(["/usr/bin/codesign", "-d", "--entitlements", "-", "--xml", str(app)],
                            capture_output=True, check=True)
    entitlements = plistlib.loads(result.stdout) if result.stdout.strip() else {}
    problems = entitlement_problems(entitlements, bundle_identifier)
    if problems:
        return problems
    profile_path = app / "Contents" / PROFILE_NAME
    profile = verified_profile(profile_path) if profile_path.is_file() else None
    problems = profile_problems(profile, entitlements, bundle_identifier, datetime.datetime.now(datetime.timezone.utc))
    if profile is not None:
        certificates = {hashlib.sha1(item).hexdigest().upper() for item in profile.get("DeveloperCertificates", ())}
        if signing_certificate_sha1(app) not in certificates:
            problems.append("the app is not signed with a certificate listed in the profile")
    return problems


def main(arguments):
    if len(arguments) != 2 or arguments[0] not in {"config", "app"}:
        print("usage: check_macos_keychain_signing.py config <repository> | app <StaDesk.app>", file=sys.stderr)
        return 2
    problems = check_config(arguments[1]) if arguments[0] == "config" else check_app(arguments[1])
    for problem in problems:
        print(f"FAIL {problem}")
    if problems:
        return 1
    print("PASS StaDesk can use its data protection Keychain group")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))

#!/usr/bin/env bash
# Lets the backend user reboot and power off the machine (the panel's power buttons).
set -euo pipefail

USER_NAME="${SUDO_USER:-$USER}"
POLKIT_RULE="/etc/polkit-1/rules.d/49-streambot-backend-power.rules"

echo "Writing polkit rule: $POLKIT_RULE"
sudo install -d -m 0755 /etc/polkit-1/rules.d
sudo tee "$POLKIT_RULE" >/dev/null <<RULE
// Streambot backend: allow "${USER_NAME}" to reboot and power off without a password.
polkit.addRule(function(action, subject) {
  if (subject.user !== "${USER_NAME}") {
    return polkit.Result.NOT_HANDLED;
  }

  var allowed = [
    "org.freedesktop.login1.reboot",
    "org.freedesktop.login1.reboot-multiple-sessions",
    "org.freedesktop.login1.power-off",
    "org.freedesktop.login1.power-off-multiple-sessions"
  ];

  if (allowed.indexOf(action.id) !== -1) {
    return polkit.Result.YES;
  }

  return polkit.Result.NOT_HANDLED;
});
RULE
sudo chmod 0644 "$POLKIT_RULE"

# The TypeScript backend's rule also allowed its pkexec NeoPixel wrapper; that is not needed any more.
sudo rm -f /etc/polkit-1/rules.d/49-stream-overlord-power.rules

if systemctl list-unit-files polkit.service >/dev/null 2>&1; then
  sudo systemctl try-restart polkit.service || true
fi

echo "Done."

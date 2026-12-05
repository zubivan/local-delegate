import json
import time

from svc.infra.settings import audit_enabled


def record(actor, action, target):
    if not audit_enabled():
        return
    with open("audit.log", "a") as f:
        f.write(json.dumps({"t": time.time(), "actor": actor, "action": action, "target": target}) + "\n")

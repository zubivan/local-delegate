import os

DEFAULT_TIMEOUT = float(os.environ.get("SVC_TIMEOUT", "30"))
LOG_LEVEL = os.environ.get("SVC_LOG_LEVEL", "info")


def audit_enabled() -> bool:
    """Audit logging is on unless explicitly disabled."""
    return os.environ.get("SVC_AUDIT_OFF", "") not in ("1", "true", "yes")

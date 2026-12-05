import time

from svc.infra import backoff


def deliver(send, event, retries=None):
    """Send an event, retrying with backoff (see infra.backoff for the limit)."""
    attempts = retries or backoff.WEBHOOK_MAX_ATTEMPTS
    for d in backoff.delays(attempts=attempts):
        if send(event):
            return True
        time.sleep(d)
    return False

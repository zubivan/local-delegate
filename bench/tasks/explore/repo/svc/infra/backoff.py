import random

WEBHOOK_MAX_ATTEMPTS = 7
DB_MAX_ATTEMPTS = 3


def delays(base=0.5, cap=30.0, attempts=WEBHOOK_MAX_ATTEMPTS):
    for i in range(attempts):
        yield min(cap, base * 2 ** i) * random.uniform(0.5, 1.0)

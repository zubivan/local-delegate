from svc.infra import audit

_PROJECTS = {}


def create(actor, pid, name):
    _PROJECTS[pid] = {"name": name}
    audit.record(actor, "create", pid)


def remove(actor, pid):
    _PROJECTS.pop(pid, None)
    audit.record(actor, "delete", pid)

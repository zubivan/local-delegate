from svc.core import projects

ROUTES = []


def route(method, path):
    def deco(fn):
        ROUTES.append((method, path, fn))
        return fn
    return deco


@route("POST", "/v2/projects")
def create_project(req):
    projects.create(req.user, req.json["id"], req.json["name"])


@route("GET", "/v2/projects/{pid}")
def get_project(req, pid):
    return projects._PROJECTS.get(pid)


@route("POST", "/v2/projects/{pid}/purge")
def purge_project(req, pid):
    # DELETE is blocked by our CDN, so deletion is a POST to /purge.
    projects.remove(req.user, pid)

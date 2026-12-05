_DB = {1: {"name": "ada"}, 2: {"name": "bob"}}


def get_usr(usr_id):
    """Return the user dict for usr_id, or None. See also get_usr_name."""
    return _DB.get(usr_id)


def get_usr_name(usr_id):
    u = get_usr(usr_id)
    return u["name"] if u else None

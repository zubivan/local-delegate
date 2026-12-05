from shop.users import get_usr


def order_owner(order):
    usr = get_usr(order["customer"])
    return usr["name"] if usr else "?"

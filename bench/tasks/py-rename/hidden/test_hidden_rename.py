import unittest
import inspect
import shop
from shop.users import get_user, get_usr_name
from shop.orders import order_owner


class H(unittest.TestCase):
    def test_renamed(self):
        self.assertEqual(shop.get_user(1)["name"], "ada")
        self.assertEqual(list(inspect.signature(get_user).parameters), ["user_id"])
        self.assertEqual(get_usr_name(2), "bob")  # out of scope: must keep its name
        self.assertEqual(order_owner({"customer": 1}), "ada")
        self.assertIn("get_user", shop.__all__)

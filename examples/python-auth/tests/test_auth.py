from app.auth import check_password, register


def test_register_stores_a_hash():
    user = register("ada@example.com", "secret")
    assert user.password_hash != "secret"
    assert check_password(user, "secret")

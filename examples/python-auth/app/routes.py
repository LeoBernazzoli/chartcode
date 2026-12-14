from app.auth import check_password, register
from app.models import User

USERS: dict[str, User] = {}


def signup(email: str, password: str) -> None:
    USERS[email] = register(email, password)


def login(email: str, password: str) -> bool:
    user = USERS.get(email)
    return user is not None and check_password(user, password)

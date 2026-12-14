import hashlib

from app.models import User


def hash_password(password: str) -> str:
    return hashlib.sha256(password.encode()).hexdigest()


def register(email: str, password: str) -> User:
    return User(email=email, password_hash=hash_password(password))


def check_password(user: User, password: str) -> bool:
    return user.password_hash == hash_password(password)

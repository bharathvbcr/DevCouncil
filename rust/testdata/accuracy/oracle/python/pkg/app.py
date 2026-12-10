def _helper(x: int) -> int:
    return x + 1


def _dead_helper() -> int:
    return 0


def main() -> int:
    return _helper(41)

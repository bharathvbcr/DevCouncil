"""`Report` is declared again, byte for byte, in vendored/rx/rows.py."""


class Report:
    def render(self) -> str:
        return ""


def build() -> Report:
    return Report()


def many() -> list[Report]:
    return [Report()]


def pair() -> tuple[Report, int]:
    return Report(), 1


def label() -> str:
    return ""

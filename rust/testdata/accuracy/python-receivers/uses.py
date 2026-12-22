from rx.rows import Report, build, label, many, pair


class Banner:
    """Same method names as Report, unrelated."""

    def render(self) -> str:
        return "banner"

    def upper(self) -> str:
        return "BANNER"


class Dial:
    @staticmethod
    def label() -> str:
        return ""

    @staticmethod
    def report() -> Report:
        return Report()

    @staticmethod
    def make() -> "Dial":
        return Dial()

    def render(self) -> str:
        return "dial"

    def upper(self) -> str:
        return "DIAL"


class Holder:
    def __init__(self, report: Report) -> None:
        self.report = report

    def held(self) -> str:
        return self.report.render()


def imported_factory() -> str:
    report = build()
    return report.render()


def loop_element() -> str:
    out = ""
    for report in many():
        out += report.render()
    return out


def index_element() -> str:
    report = many()[0]
    return report.render()


def tuple_element() -> str:
    report, _count = pair()
    return report.render()


def external_return() -> str:
    text = label()
    return text.upper()


def rebound() -> str:
    report = build()
    report = Banner()
    return report.render()


def head_own() -> str:
    return Dial.make().render()


def head_other() -> str:
    return Dial.report().render()


def head_external() -> str:
    return Dial.label().upper()

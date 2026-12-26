"""Fixture for the SCIP decoder: indexed by a real scip-python."""


class Base:
    def handle(self):
        return 0


class Impl(Base):
    def __init__(self):
        self.ready = True
        self.value = leaf()

    def handle(self):
        return leaf()


def leaf():
    return 1


def entry():
    item = Impl()
    return item.handle() + leaf()


TOTAL = leaf()

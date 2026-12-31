"""Structured profile validation failures suitable for external agents."""


class ProfileError(ValueError):
    """A rejected model or setting, with a stable machine-readable location."""

    def __init__(
        self, code: str, message: str, resource: str = "", field: str = ""
    ) -> None:
        super().__init__(message)
        self.code = code
        self.message = message
        self.resource = resource
        self.field = field

    def to_dict(self) -> dict[str, str]:
        return {
            "code": self.code,
            "message": self.message,
            "resource": self.resource,
            "field": self.field,
        }

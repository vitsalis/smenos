from __future__ import annotations

import json

try:
    import tomllib as _stdlib_tomllib

    TOMLDecodeError = _stdlib_tomllib.TOMLDecodeError
    loads = _stdlib_tomllib.loads
except ModuleNotFoundError:

    class TOMLDecodeError(ValueError):
        pass

    _BARE_KEY_CHARS = set(
        "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789_-"
    )

    class _Parser:
        def __init__(self, src: str):
            self.src = src
            self.n = len(src)
            self.i = 0

        def _skip_ws_and_comment(self) -> None:
            while self.i < self.n and self.src[self.i] in (" ", "\t"):
                self.i += 1
            if self.i < self.n and self.src[self.i] == "#":
                while self.i < self.n and self.src[self.i] != "\n":
                    self.i += 1

        def _skip_ws_newlines_comments(self) -> None:
            while self.i < self.n:
                ch = self.src[self.i]
                if ch in (" ", "\t", "\r", "\n"):
                    self.i += 1
                elif ch == "#":
                    while self.i < self.n and self.src[self.i] != "\n":
                        self.i += 1
                else:
                    break

        def _expect(self, expected: str) -> None:
            if not self.src.startswith(expected, self.i):
                raise TOMLDecodeError(f"expected {expected!r} at offset {self.i}")
            self.i += len(expected)

        def _parse_basic_string(self, multiline: bool) -> str:
            if multiline:
                self._expect('"""')
                if self.i < self.n and self.src[self.i] == "\r":
                    self.i += 1
                if self.i < self.n and self.src[self.i] == "\n":
                    self.i += 1
                out = []
                while self.i < self.n:
                    if self.src.startswith('"""', self.i):
                        q = 0
                        while (
                            self.i + q < self.n
                            and self.src[self.i + q] == '"'
                            and q < 5
                        ):
                            q += 1
                        out.append('"' * (q - 3))
                        self.i += q
                        return "".join(out)
                    ch = self.src[self.i]
                    if ch == "\\":
                        out.append(self._parse_escape(True))
                    else:
                        out.append(ch)
                        self.i += 1
                raise TOMLDecodeError("unterminated multiline string")
            self._expect('"')
            out = []
            while self.i < self.n:
                ch = self.src[self.i]
                if ch == '"':
                    self.i += 1
                    return "".join(out)
                if ch in ("\r", "\n"):
                    raise TOMLDecodeError("newline in basic string")
                if ch == "\\":
                    out.append(self._parse_escape(False))
                else:
                    out.append(ch)
                    self.i += 1
            raise TOMLDecodeError("unterminated basic string")

        def _parse_escape(self, multiline: bool) -> str:
            self.i += 1
            if self.i >= self.n:
                raise TOMLDecodeError("trailing backslash")
            ch = self.src[self.i]
            if multiline and ch in (" ", "\t", "\r", "\n"):
                while self.i < self.n and self.src[self.i] in (" ", "\t"):
                    self.i += 1
                if self.i < self.n and self.src[self.i] in ("\r", "\n"):
                    while self.i < self.n and self.src[self.i] in (
                        " ",
                        "\t",
                        "\r",
                        "\n",
                    ):
                        self.i += 1
                    return ""
                raise TOMLDecodeError("invalid line-ending backslash")
            self.i += 1
            simple = {
                "b": "\b",
                "t": "\t",
                "n": "\n",
                "f": "\f",
                "r": "\r",
                '"': '"',
                "\\": "\\",
            }
            if ch in simple:
                return simple[ch]
            if ch in ("u", "U"):
                width = 4 if ch == "u" else 8
                hex_part = self.src[self.i : self.i + width]
                if len(hex_part) != width:
                    raise TOMLDecodeError("short unicode escape")
                self.i += width
                try:
                    code = int(hex_part, 16)
                except ValueError as exc:
                    raise TOMLDecodeError("bad unicode escape") from exc
                return chr(code)
            raise TOMLDecodeError(f"invalid escape \\{ch}")

        def _parse_literal_string(self, multiline: bool) -> str:
            if multiline:
                self._expect("'''")
                if self.i < self.n and self.src[self.i] == "\r":
                    self.i += 1
                if self.i < self.n and self.src[self.i] == "\n":
                    self.i += 1
                start = self.i
                while self.i < self.n:
                    if self.src.startswith("'''", self.i):
                        q = 0
                        while (
                            self.i + q < self.n
                            and self.src[self.i + q] == "'"
                            and q < 5
                        ):
                            q += 1
                        val = self.src[start : self.i] + ("'" * (q - 3))
                        self.i += q
                        return val
                    self.i += 1
                raise TOMLDecodeError("unterminated multiline literal string")
            self._expect("'")
            start = self.i
            while self.i < self.n:
                ch = self.src[self.i]
                if ch == "'":
                    val = self.src[start : self.i]
                    self.i += 1
                    return val
                if ch in ("\r", "\n"):
                    raise TOMLDecodeError("newline in literal string")
                self.i += 1
            raise TOMLDecodeError("unterminated literal string")

        def _parse_key_segment(self) -> str:
            if self.i >= self.n:
                raise TOMLDecodeError("expected key")
            ch = self.src[self.i]
            if ch == '"':
                if self.src.startswith('"""', self.i):
                    raise TOMLDecodeError("multiline key not allowed")
                return self._parse_basic_string(False)
            if ch == "'":
                if self.src.startswith("'''", self.i):
                    raise TOMLDecodeError("multiline key not allowed")
                return self._parse_literal_string(False)
            start = self.i
            while self.i < self.n and self.src[self.i] in _BARE_KEY_CHARS:
                self.i += 1
            if self.i == start:
                raise TOMLDecodeError(f"invalid key at offset {self.i}")
            return self.src[start : self.i]

        def _parse_key(self) -> list[str]:
            parts = [self._parse_key_segment()]
            while True:
                self._skip_ws_and_comment()
                if self.i < self.n and self.src[self.i] == ".":
                    self.i += 1
                    self._skip_ws_and_comment()
                    parts.append(self._parse_key_segment())
                else:
                    break
            return parts

        def _parse_value(self):
            if self.i >= self.n:
                raise TOMLDecodeError("expected value")
            ch = self.src[self.i]
            if self.src.startswith('"""', self.i):
                return self._parse_basic_string(True)
            if ch == '"':
                return self._parse_basic_string(False)
            if self.src.startswith("'''", self.i):
                return self._parse_literal_string(True)
            if ch == "'":
                return self._parse_literal_string(False)
            if ch == "[":
                self.i += 1
                arr = []
                while True:
                    self._skip_ws_newlines_comments()
                    if self.i < self.n and self.src[self.i] == "]":
                        self.i += 1
                        return arr
                    arr.append(self._parse_value())
                    self._skip_ws_newlines_comments()
                    if self.i < self.n and self.src[self.i] == ",":
                        self.i += 1
                        continue
                    if self.i < self.n and self.src[self.i] == "]":
                        self.i += 1
                        return arr
                    raise TOMLDecodeError("expected ',' or ']' in array")
            if ch == "{":
                self.i += 1
                tbl = {}
                self._skip_ws_and_comment()
                if self.i < self.n and self.src[self.i] == "}":
                    self.i += 1
                    return tbl
                while True:
                    self._skip_ws_and_comment()
                    key = self._parse_key()
                    self._skip_ws_and_comment()
                    self._expect("=")
                    self._skip_ws_and_comment()
                    val = self._parse_value()
                    _assign_dotted(tbl, key, val)
                    self._skip_ws_and_comment()
                    if self.i < self.n and self.src[self.i] == ",":
                        self.i += 1
                        self._skip_ws_and_comment()
                        continue
                    if self.i < self.n and self.src[self.i] == "}":
                        self.i += 1
                        return tbl
                    raise TOMLDecodeError("expected ',' or '}' in inline table")
            start = self.i
            while self.i < self.n and self.src[self.i] not in (
                " ",
                "\t",
                "\r",
                "\n",
                "#",
                ",",
                "]",
                "}",
            ):
                self.i += 1
            tok = self.src[start : self.i]
            if not tok:
                raise TOMLDecodeError(f"unexpected character at offset {self.i}")
            if tok == "true":
                return True
            if tok == "false":
                return False
            cleaned = tok.replace("_", "")
            try:
                if cleaned.startswith(("0x", "0o", "0b")):
                    return int(cleaned, 0)
                if any(c in cleaned for c in (".", "e", "E", "inf", "nan")):
                    return float(cleaned)
                return int(cleaned, 10)
            except ValueError as exc:
                try:
                    return json.loads(tok)
                except Exception:
                    raise TOMLDecodeError(f"invalid scalar {tok!r}") from exc

        def _expect_line_end(self) -> None:
            self._skip_ws_and_comment()
            if self.i >= self.n:
                return
            if self.src[self.i] == "\r":
                self.i += 1
            if self.i < self.n and self.src[self.i] == "\n":
                self.i += 1
                return
            raise TOMLDecodeError(f"unexpected trailing characters at offset {self.i}")

        def parse(self) -> dict:
            root = {}
            cur = root
            while True:
                self._skip_ws_newlines_comments()
                if self.i >= self.n:
                    return root
                if self.src.startswith("[[", self.i):
                    self.i += 2
                    self._skip_ws_and_comment()
                    key = self._parse_key()
                    self._skip_ws_and_comment()
                    self._expect("]]")
                    self._expect_line_end()
                    parent = _navigate_table(root, key[:-1])
                    last = key[-1]
                    if last not in parent:
                        parent[last] = []
                    if not isinstance(parent[last], list):
                        raise TOMLDecodeError(f"{last!r} is not an array of tables")
                    cur = {}
                    parent[last].append(cur)
                elif self.src[self.i] == "[":
                    self.i += 1
                    self._skip_ws_and_comment()
                    key = self._parse_key()
                    self._skip_ws_and_comment()
                    self._expect("]")
                    self._expect_line_end()
                    cur = _navigate_table(root, key)
                else:
                    key = self._parse_key()
                    self._skip_ws_and_comment()
                    self._expect("=")
                    self._skip_ws_and_comment()
                    val = self._parse_value()
                    self._expect_line_end()
                    _assign_dotted(cur, key, val)

    def _navigate_table(base: dict, parts: list[str]) -> dict:
        cur = base
        for part in parts:
            if part not in cur:
                cur[part] = {}
            nxt = cur[part]
            if isinstance(nxt, list):
                if not nxt:
                    raise TOMLDecodeError(f"empty array table {part!r}")
                cur = nxt[-1]
            elif isinstance(nxt, dict):
                cur = nxt
            else:
                raise TOMLDecodeError(f"cannot redefine scalar {part!r} as table")
        return cur

    def _assign_dotted(base: dict, parts: list[str], val) -> None:
        cur = _navigate_table(base, parts[:-1])
        last = parts[-1]
        if last in cur:
            raise TOMLDecodeError(f"duplicate key {last!r}")
        cur[last] = val

    def loads(text: str) -> dict:
        if not isinstance(text, str):
            raise TypeError("expected str")
        return _Parser(text).parse()

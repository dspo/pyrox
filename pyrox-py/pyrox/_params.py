"""参数标记：声明 handler 参数从请求的哪里取值，以及取值时的约束。

与 :mod:`pyrox._depends` 的 :class:`~pyrox._depends.DependsMarker` 并列：依赖是完全自定义的
提取函数，参数标记只改变**查找位置**与**约束**，值的类型仍来自参数注解。

- :class:`Query` — 查询字符串
- :class:`Path` — 路径参数
- :class:`Header` — 请求头
- :class:`Cookie` — Cookie
- :class:`Body` — 请求体中的单个字段

约束（``ge``、``le``、``min_length`` 等）在加载期用 Pydantic 编译成校验器：生成一个
只含该约束的 ``Annotated[T, ...]`` 类型，用 ``TypeAdapter`` 校验。运行期只有一次
``validate_python`` 调用，不解析约束。
"""

from __future__ import annotations

from typing import Annotated, Any, Callable, TypeVar

import pydantic

__all__ = ["ParamMarker", "Query", "Path", "Header", "Cookie", "Body", "Form", "File"]

T = TypeVar("T")


class ParamMarker:
    """参数标记的基类。``source`` 决定去请求的哪里取值，``constraints`` 是 Pydantic 的约束关键字。

    ``default_factory`` 与 ``dataclasses`` 同名：参数缺失时调用它得到默认值，每次调用新建一个对象，
    因此 ``Query(default_factory=list)`` 这种可变默认值不会在请求之间共享。
    """

    source: str = ""
    __slots__ = ("alias", "constraints", "default_factory", "_adapter", "_constraint")

    def __init__(self, alias: str | None = None, *, default_factory: Callable[[], Any] | None = None, **constraints: Any) -> None:
        # ``Query(...)`` / ``File(...)`` 是 FastAPI 的必填写法：省略号不是别名。
        if alias is Ellipsis:
            alias = None
        self.alias = alias
        self.constraints = constraints
        self.default_factory = default_factory
        # 加载期由 bind 填充。
        self._adapter: pydantic.TypeAdapter[Any] | None = None
        self._constraint: pydantic.TypeAdapter[Any] | None = None

    def bind(self, target: Any) -> None:
        """把约束绑定到参数的类型上，编译校验器。

        约束通过 ``Annotated[T, Field(**constraints)]`` 交给 Pydantic：``ge``、``le``、``min_length``
        等关键字与 ``pydantic.Field`` 一致。没有约束时只做类型转换。
        """
        if self.source == "file":
            return  # UploadFile 由引擎构造，不经过 Pydantic
        self._adapter = pydantic.TypeAdapter(target if target is not None else Any)
        if self.constraints:
            # 约束只对 Optional 的非 None 分支生效：str | None 不应因为 Field(min_length=1) 而拒绝 None。
            self._constraint = pydantic.TypeAdapter(Annotated[(target, pydantic.Field(**self.constraints))])

    def validate(self, name: str, value: Any) -> Any:
        if self._adapter is None:
            return value
        try:
            value = self._adapter.validate_python(value)
            # None 已通过类型校验；约束（ge、min_length 等）只针对有值的情形。
            if self._constraint is not None and value is not None:
                value = self._constraint.validate_python(value)
            return value
        except pydantic.ValidationError as exc:
            raise _constraint_error(name, value, exc) from None


def _constraint_error(name: str, value: Any, exc: pydantic.ValidationError) -> Exception:
    # 延迟导入：避免循环。
    from pyrox._signature import ConstraintViolation

    first = exc.errors()[0] if exc.errors() else {"msg": "invalid value"}
    return ConstraintViolation(name, value, first.get("msg", "invalid value"))


class Query(ParamMarker):
    """从查询字符串取值：``page: Annotated[int, Query(ge=1)] = 1``。"""

    source = "query"


class Path(ParamMarker):
    """从路径参数取值：``id: Annotated[int, Path(ge=1)]``。"""

    source = "path"


class Header(ParamMarker):
    """从请求头取值，名称大小写不敏感：``token: Annotated[str, Header(alias="X-Token")]``。

    没有给 ``alias`` 时参数名中的下划线转为连字符（与 FastAPI 的 ``convert_underscores`` 一致）：
    ``x_forwarded_for: Annotated[str | None, Header()]`` 读的是 ``X-Forwarded-For`` 头。
    写 ``Header(alias="x_forwarded_for", convert_underscores=False)`` 可以保留字面名称。

    注解为 ``list[str]`` 时取同名头的全部值（按出现顺序），并把 ``X-Forwarded-For: a, b`` 这种
    逗号分隔的值拆开：``Annotated[list[str], Header()]`` -> ``["a", "b"]``。
    """

    source = "header"
    __slots__ = ("convert_underscores",)

    def __init__(self, alias: str | None = None, convert_underscores: bool = True, *, default_factory: Callable[[], Any] | None = None, **constraints: Any) -> None:
        super().__init__(alias, default_factory=default_factory, **constraints)
        self.convert_underscores = convert_underscores


class Cookie(ParamMarker):
    """从 Cookie 取值：``session: Annotated[str | None, Cookie()] = None``。"""

    source = "cookie"


class Body(ParamMarker):
    """从 JSON 请求体中按字段名取值：``name: Annotated[str, Body()]``。

    多个 Body 参数共享同一次请求体读取。
    """

    source = "body"


class Form(ParamMarker):
    """从表单取值：``application/x-www-form-urlencoded`` 或 ``multipart/form-data`` 的文本字段。

    ``title: Annotated[str, Form()]``。与 ``File()`` 参数共存时共享同一次 multipart 解析。
    """

    source = "form"


class File(ParamMarker):
    """从 ``multipart/form-data`` 的文件部分取值：``avatar: Annotated[UploadFile, File()]``。

    值是 :class:`pyrox.http.UploadFile`，有 ``filename``、``content_type``、``size``、``read()``。
    """

    source = "file"

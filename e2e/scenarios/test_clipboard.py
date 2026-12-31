from __future__ import annotations

from typing import TYPE_CHECKING

import pytest

from e2e.model import BlockedError

if TYPE_CHECKING:
    from e2e.pages.toolbox import Toolbox
    from e2e.runner import Evidence

_EDITOR = "剪贴板草稿"


@pytest.mark.acceptance(
    {"cross-clipboard/retain-draft-on-navigation": "3ac0d6fa11674737cb07282c3fd69383d299af553dda35c0de6418ecf954b5ce"}
)
def test_clipboard_draft(toolbox: Toolbox, evidence: Evidence) -> None:
    window = toolbox.open("跨机剪贴板")
    if window.enabled("Button", name="清空草稿") or window.value(_EDITOR):
        message = "跨机剪贴板已有草稿，不能确认本轮独占"
        raise BlockedError(message)

    # 只在编辑框中输入合成短文，不粘贴、不发送，也不更改仓库配置。
    draft = "周六 09:30 在公园北门集合。"
    expected_size = f"合计 {len(draft.encode())} 字节"
    window.set_text(draft, placeholder=_EDITOR)
    before = window.wait_text(("合计 ",))
    window.invoke("Button", name="MD 整理")
    _ = window.wait_text((toolbox.MD_IDLE,))
    window.invoke("Button", name="跨机剪贴板")
    retained = window.value(_EDITOR)
    after = window.wait_text(("合计 ",))
    evidence.check(
        "cross-clipboard/retain-draft-on-navigation",
        matched=retained == draft and before.startswith(expected_size) and after.startswith(expected_size),
    )

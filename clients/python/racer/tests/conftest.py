# Copyright (c) Microsoft Corporation.
# SPDX-License-Identifier: Apache-2.0
import os
import sys

import pytest

sys.path.insert(0, os.path.dirname(__file__))

from fakeserver import FakeRacer  # noqa: E402

import racer._wire  # noqa: E402

SMALL_PAGE = 4096


@pytest.fixture
def small_pages(monkeypatch):
    monkeypatch.setattr(racer._wire, "PAGE_SIZE", SMALL_PAGE)
    return SMALL_PAGE


@pytest.fixture
def server(tmp_path, small_pages):
    s = FakeRacer(str(tmp_path / "s"))
    yield s
    s.close()


def import_torch(*, allow_module_level=False):
    """Return the torch package, or fail instead of skipping when required.

    Real-torch tests skip when torch is not installed. Set
    RACER_TORCH_TESTS=require to make a missing installation fail, so CI
    cannot pass without running them.
    """
    try:
        import torch
    except ImportError as exc:
        why = f"torch is not importable: {exc}"
        if os.environ.get("RACER_TORCH_TESTS") == "require":
            pytest.fail(f"RACER_TORCH_TESTS=require but {why}", pytrace=False)
        pytest.skip(why, allow_module_level=allow_module_level)
    return torch

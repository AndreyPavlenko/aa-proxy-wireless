#!/usr/bin/env python3
"""Runs the DHU device suite; every option overrides its environment variable (see README.md)."""

import argparse
import os
import sys
import unittest
from pathlib import Path


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--serial", dest="DHU_SERIAL", help="adb serial of the phone")
    p.add_argument("--dhu-bin", dest="DHU_BIN", help="desktop-head-unit binary")
    p.add_argument("--config", dest="DHU_CONFIG", help="DHU .ini file")
    p.add_argument("--report-dir", dest="DHU_REPORT_DIR", help="logs and relay statistics go here")
    p.add_argument(
        "--allow-aa-kill",
        dest="DHU_ALLOW_AA_KILL",
        action="store_const",
        const="1",
        help="also run the test that crashes Android Auto",
    )
    p.add_argument("-k", action="append", metavar="PATTERN", help="only tests whose name matches; repeatable")
    args = vars(p.parse_args())
    patterns = args.pop("k")
    os.environ.update({k: v for k, v in args.items() if v})

    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
    loader = unittest.TestLoader()
    if patterns:
        loader.testNamePatterns = [k if "*" in k else f"*{k}*" for k in patterns]
    result = unittest.TextTestRunner(verbosity=2).run(loader.loadTestsFromName("dhu_test.test_dhu_suite"))
    # Nothing run (no DHU, no phone, no match) is not a pass
    return 0 if result.wasSuccessful() and result.testsRun > 0 else 1


if __name__ == "__main__":
    sys.exit(main())

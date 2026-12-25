from pathlib import Path
import runpy

module = runpy.run_path(str(Path(__file__).with_name("retire-previews.py")))
first = {"uid": "dpl_A", "target": None, "name":"pgarbor-previews", "created":1,
         "projectId":module["PROJECT"], "meta":{"pgarborPR":"246","revision":"a"*40}}
second = dict(first, uid="dpl_B", created=2, readyState="READY",
              meta={"pgarborPR":"246","revision":"b"*40})
excluded = [dict(first,target="production"), dict(first,projectId="wrong"), dict(first,meta={})]


def select(state, sha="b"):
    return [row for row, snapshot in module["candidates"]([first,second,*excluded],
                lambda n: {"state":state, "head":{"sha":sha*40}})]


assert select("closed") == [first,second]
assert select("open") == [first]
assert select("open","c") == []
second["readyState"] = "ERROR"
assert select("open") == []

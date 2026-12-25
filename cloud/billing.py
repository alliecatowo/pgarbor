"""Local unit economics and read-only Stripe sandbox reconciliation. Prices in cents."""
import argparse
import json
import subprocess
from pathlib import Path

PLANS = json.loads(Path(__file__).with_name("plans.json").read_text())


def scenario(plan, period, utilization=1.0, support_multiplier=1.0):
    """Estimates in USD per workspace month. Rates are assumptions to replace with invoices."""
    if period not in ("month", "year") or min(utilization, support_multiplier) < 0:
        raise ValueError("Invalid billing scenario")
    p = PLANS[plan]
    months = 12 if period == "year" else 1
    revenue = p[period] / (100 * months)
    fees = revenue * 0.036 + 0.30 / months
    variable = utilization * (p["compute_hours"] * .025 + p["storage_gb"] * .18 + p["egress_gb"] * .08)
    costs = variable + p["support_usd"] * support_multiplier + fees + .35
    contribution = revenue - costs
    return dict(revenue=revenue, costs=costs, contribution=contribution, margin=contribution/revenue)


def verify_prices(plan, prices):
    p = PLANS[plan]
    result = {}
    for interval in ("month", "year"):
        lookup = p["product"] + "_" + interval
        matches = [item for item in prices if item.get("lookup_key") == lookup]
        if len(matches) != 1:
            raise ValueError(f"Missing or duplicate price for {lookup}")
        price = matches[0]
        recurring = price.get("recurring") or {}
        if (price.get("livemode") is not False or price.get("active") is not True
                or price.get("product") != p["product"] or price.get("currency") != "usd"
                or price.get("unit_amount") != p[interval] or recurring.get("interval") != interval
                or recurring.get("interval_count") != 1 or recurring.get("usage_type") != "licensed"):
            raise ValueError(f"Unexpected sandbox price for {lookup}")
        result[interval] = price["id"]
    return result


def sandbox(plan):
    response = subprocess.check_output(
        ["stripe", "prices", "list", "--product", PLANS[plan]["product"], "--limit", "100"],
        timeout=30)
    return verify_prices(plan, json.loads(response)["data"])


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--check-sandbox", action="store_true")
    args = parser.parse_args()
    for name in PLANS:
        if args.check_sandbox:
            sandbox(name)
            print(name, "sandbox catalog matches")
        for term in ["month", "year"]:
            for load in [1, 2]:
                model = scenario(name, term, load, load)
                print(name, term, f"{load}x", " ".join(f"{k}={v:.3f}" for k, v in model.items()))

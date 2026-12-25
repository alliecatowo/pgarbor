// Plan limits are checked against the development catalog by site/smoke.py.
const plans = document.querySelectorAll('.plans section[data-limits]');
const form = document.querySelector('.estimate');
const result = form.querySelector('output');
function recommend() {
  const usage = Array.from(form.querySelectorAll('input'), input => input.valueAsNumber);
  if (!form.checkValidity()) {
    result.textContent = 'Enter whole numbers within the limits shown.';
    return;
  }
  const match = Array.from(plans).find(plan =>
    plan.dataset.limits.split(',').every((limit, index) => usage[index] <= Number(limit)));
  if (!match) {
    result.textContent = 'This workload exceeds both proposed plans. Larger workspaces need separate sizing.';
    return;
  }
  const yearly = document.querySelector('#annual').checked;
  const price = match.querySelector(yearly ? '.yearly strong' : '.monthly strong').textContent;
  result.textContent = match.querySelector('h2').textContent + ' · ' + price + (yearly ? ' per year' : ' per month');
}
form.addEventListener('input', recommend);
document.querySelectorAll('input[name=term]').forEach(input => input.addEventListener('change', recommend));
recommend();

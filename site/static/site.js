for (const pre of document.querySelectorAll('article pre, .showcase pre')) {
  const copy = document.createElement('button');
  copy.textContent = 'Copy';
  copy.onclick = async () => {
    try {
      await navigator.clipboard.writeText(pre.innerText);
      copy.textContent = 'Copied';
    } catch {
      copy.textContent = 'Select manually';
    }
    setTimeout(() => copy.textContent = 'Copy', 1800);
  };
  const box = document.createElement('div');
  box.className = 'snippet';
  pre.replaceWith(box);
  box.append(copy, pre);
}

const search = document.querySelector('.sidebar input');
if (search) {
  search.hidden = false;
  search.oninput = () => {
    const terms = search.value.trim().toLowerCase().split(/\s+/);
    const links = document.querySelectorAll('.sidebar a');
    for (const link of links) {
      const text = (link.textContent + ' ' + link.dataset.search).toLowerCase();
      link.hidden = !terms.every(term => text.includes(term));
    }
    search.nextElementSibling.hidden = !!document.querySelector('.sidebar a:not([hidden])');
  };
}

const example = document.querySelector('.change fieldset');
if (example) {
  const copy = document.querySelector('.change button');
  const output = document.querySelector('.change output');
  let refs = [];
  const update = () => {
    refs = [...new Set(Array.from(example.querySelectorAll('input:checked'),
      box => box.parentElement.nextElementSibling.value.trim().toLowerCase()))];
    const valid = refs.every(ref => /^[a-z0-9-]+\/[a-z0-9_.-]+#[1-9][0-9]{0,9}$/.test(ref));
    copy.hidden = !valid || !refs.length;
    copy.textContent = 'Copy PR list';
    if (!valid) output.textContent = 'Use owner/repository#123 for each PR.';
    else output.textContent = refs.length
      ? refs.length + (refs.length === 1 ? ' pull request' : ' pull requests') + ' · 1 preview slot'
      : 'Choose a pull request to plan a preview.';
  };
  copy.onclick = async () => {
    const list = refs.join(' ');
    try {
      await navigator.clipboard.writeText(list);
      if (refs.join(' ') === list) copy.textContent = 'Copied';
    } catch {
      if (refs.join(' ') === list) output.textContent = list;
    }
  };
  example.addEventListener('input', update);
  update();
}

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

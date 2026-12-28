(() => {
   const output = document.createElement('section');
   for (const node of document.querySelectorAll('.chapter-view .reader-area p')) {
     if (!node.getClientRects().length) continue;
     const paragraph = document.createElement('p');
     paragraph.textContent = node.innerText;
     output.appendChild(paragraph);
   }
   return {html: output.innerHTML};
 })()

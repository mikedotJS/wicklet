for (const block of document.querySelectorAll('.block')) {
  const button = document.createElement('button')
  button.className = 'copy'
  button.textContent = 'Copy'
  button.setAttribute('aria-live', 'polite')
  button.onclick = async () => {
    try {
      await navigator.clipboard.writeText(block.querySelector('pre').textContent)
      button.textContent = 'Copied'
    } catch {
      getSelection().selectAllChildren(block.querySelector('pre'))
      button.textContent = 'Press ⌘C / Ctrl+C'
    }
    setTimeout(() => (button.textContent = 'Copy'), 2000)
  }
  block.append(button)
}

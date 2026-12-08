import { root, useEffect, useState } from '@lynx-js/react';

// An effect queries a node its own re-render added before hydration. The
// first-screen event must hydrate before that effect runs, or the query
// reaches the main thread ahead of the patch that creates the node.
function App() {
  const [name, setName] = useState('');
  useEffect(() => {
    setName('dynamic-view');
  }, []);
  useEffect(() => {
    if (!name) return;
    lynx.createSelectorQuery()
      .select(`#${name}`)
      .invoke({
        method: 'boundingClientRect',
        success: (rect) => {
          if (rect.top !== 40 || rect.height !== 80) {
            throw new Error(`unexpected rect: ${JSON.stringify(rect)}`);
          }
          console.log('react-query-new-node verified');
        },
        fail: (status) => {
          throw new Error(`query of a new node failed: ${JSON.stringify(status)}`);
        },
      })
      .exec();
  }, [name]);
  return (
    <view>
      <view id='static-control' style={{ width: '120px', height: '40px' }} />
      {!!name && (
        <view
          key={name}
          id={name}
          style={{ width: '120px', height: '80px', backgroundColor: 'green' }}
        />
      )}
    </view>
  );
}

root.render(<App />);
